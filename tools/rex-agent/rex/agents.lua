-- Agent actions for Rex's command palette (tools/rex-agent/README.md says how to load them):
--
--   agents_list   Agents: List               every agent pane and its state, as text
--   agents_go     Agents: Go to…             pick any agent pane, needing-you ones first
--   agents_next   Agents: Next Needing You   jump to the next blocked/errored, then finished, agent
--   agents_spawn  Agents: Spawn Worker…      brief + preset + here or a new worktree
--
-- and the rule that lets Rex restore rex-agent workers after a server restart. Agents are found
-- from the status Claude Code, Codex and agy report to Rex (Program Status Protocol). Load it
-- from ~/.config/rex/init.lua with `local agents = require("agents")`, then bind keys:
--   rex.bind("ctrl+cmd+a", "agents_go")
-- Each worker spawned with `rex-agent spawn --task` shows its Muster task id and title, read
-- from its run folder (or one batched `muster --json list` call if the local brief lacks one).
-- Agents: List and Go to… also show the agents on Debian's Rex server, after the Mac's: set
-- `agents.debian` to nil if there is none.

local HOME = os.getenv("HOME") or ""

local M = {
  rex_agent = HOME .. "/.local/bin/rex-agent",
  rex_agent_home = HOME .. "/.claude/rex-agent",
  muster = HOME .. "/.local/bin/muster",
  rex = HOME .. "/Library/Application Support/com.superlogical.rex/RexServer/Versions/Current/" ..
        "Rex Server.app/Contents/MacOS/rex",
  -- Debian's name, both as a Rex host's label and as a host of `rex-agent --host`.
  debian = "debian",
}

-- This file, for a `rex do` on another server to load.
local SOURCE = debug.getinfo(1, "S").source:gsub("^@", "") -- Rex gives the bare path

-- Seconds. Debian's two calls bound its share of an action's 30 s.
local DEBIAN_PANES_TIMEOUT = 5
local DEBIAN_CLAIMS_TIMEOUT = 4
local LOCAL_PANES_TIMEOUT = 3

-- A claim or project in Rex's environment must not leak into `muster` calls.
local CLEAN_ENV = {
  MUSTER_AGENT = false,
  MUSTER_TASK = false,
  MUSTER_TOKEN = false,
  MUSTER_PROJECT = false,
}

-- Rex's picker holds at most 2,000 items.
local MAX_PICKER_ITEMS = 2000

-- Cap task titles to Muster's 200-character title limit and bound heading reads.
local MAX_TITLE_CHARS = 200
local MAX_HEADING_BYTES = 4096

local AGENT_APPS = { ["claude-code"] = "Claude", codex = "Codex", antigravity = "Antigravity" }
local RANK = { blocked = 1, error = 2, done = 3, idle = 4, working = 5 }
local MARK = { blocked = "⚠︎ needs you", error = "✕ error", done = "✓ done",
               working = "… working", idle = "· idle" }
local ENDED_STATUS = { closed = "closed", blocked = "blocked", released = "open" }

-- How rows and notes name the other machine: "Debian", or else what `agents.debian` says.
local function host_name(server)
  return server == "debian" and "Debian" or server
end

local function trim(s)
  if type(s) ~= "string" then return "" end
  return (s:gsub("^%s+", ""):gsub("%s+$", ""))
end

-- Replaces C0/DEL/C1 control characters and Unicode line/paragraph separators with
-- spaces, strips Unicode bidirectional control characters, and trims whitespace.
local function one_line(s)
  if type(s) ~= "string" then return "" end
  s = s:gsub("[%z\1-\31\127]+", " ")
  s = s:gsub("\194[\128-\159]", " ")
  s = s:gsub("\226\128[\168\169]", " ")
  s = s:gsub("\226\128[\142\143\170-\174]", "")
  s = s:gsub("\226\129[\166-\169]", "")
  s = s:gsub("\216\156", "")
  return trim(s)
end

-- Caps `s` to at most `max_chars` UTF-8 code points (including a trailing "…" if cut)
-- without splitting a multi-byte UTF-8 sequence.
local function cap_utf8(s, max_chars)
  if #s <= max_chars then return s end
  local count, cut_at, i, len = 0, nil, 1, #s
  while i <= len do
    local b = s:byte(i)
    if b < 128 or b >= 192 then
      if count == max_chars - 1 then cut_at = i - 1 end
      if count == max_chars then
        return trim(s:sub(1, cut_at)) .. "…"
      end
      count = count + 1
    end
    i = i + 1
  end
  return s
end

local function clean_title(s)
  local t = one_line(s)
  if t == "" then return nil end
  return cap_utf8(t, MAX_TITLE_CHARS)
end

local function read_file(path)
  local f = io.open(path, "r")
  if not f then return nil end
  local text = f:read("*a")
  f:close()
  return text
end

local function read_first_line(path)
  local f = io.open(path, "r")
  if not f then return nil end
  local chunk = f:read(MAX_HEADING_BYTES)
  f:close()
  if type(chunk) ~= "string" then return nil end
  return chunk:match("^([^\r\n]*)")
end

-- Into the server's log. `rex.log` from an action shows up nowhere (Rex 1.0.1); `print` does.
local function log(msg)
  print("agents: " .. msg)
end

local function decode_json(text)
  if type(text) ~= "string" or text == "" then return nil end
  local val = rex.json.decode(text)
  if type(val) == "table" then return val end
  return nil
end

local function safe_run_name(name)
  if type(name) ~= "string" or name == "" or name == "." or name == ".." then return false end
  return name:find("[/\\]") == nil and name:find("%z") == nil
end

-- The title heads the brief `rex-agent spawn --task` wrote: "# <id>: <title>".
local function title_from_heading(text, id)
  if type(text) ~= "string" or type(id) ~= "string" or id == "" then return nil end
  local first = text:sub(1, MAX_HEADING_BYTES):match("^([^\r\n]*)") or ""
  local head = "# " .. id .. ": "
  if first:sub(1, #head) ~= head then return nil end
  return clean_title(first:sub(#head + 1))
end

-- Reads a run's task id, local title and ended status from its files. Never reads or
-- exposes the claim token stored beside them in muster.json / meta.json.
local function claim_from_run(dir, meta)
  local claim = decode_json(read_file(dir .. "/muster.json"))
  if not claim and type(meta) == "table" and type(meta.muster) == "table" then
    claim = meta.muster
  end
  if not claim then return nil end
  local id = one_line(claim.task)
  if id == "" then return nil end

  local status = nil
  if type(claim.ended) == "table" and next(claim.ended) ~= nil then
    local e = claim.ended
    local es = type(e.status) == "string" and one_line(e.status) or ""
    local eh = type(e.how) == "string" and one_line(e.how) or ""
    if es ~= "" then
      status = es
    elseif eh ~= "" then
      status = ENDED_STATUS[eh] or eh
    else
      status = "ended"
    end
  end

  local title = title_from_heading(read_first_line(dir .. "/task.md"), id)
  if not title and type(meta) == "table" then
    title = title_from_heading(meta.task, id)
  end
  if not title and type(claim.title) == "string" then
    title = clean_title(claim.title)
  end

  return { id = id, title = title, status = status }
end

-- Maps local panes' block_ids to their rex-agent run folders. Checks <runs>/<window>
-- first (0 subprocesses for normal tabs), and falls back to one `/bin/ls -1` scan of the
-- runs folder for split panes or renamed tabs.
local function runs_for_panes(panes)
  if type(M.rex_agent_home) ~= "string" or M.rex_agent_home == "" then return {} end
  local want = {}
  for _, p in ipairs(panes) do
    if type(p) == "table" and not p.server and type(p.block_id) == "string" and p.block_id ~= "" then
      want[p.block_id] = true
    end
  end
  if next(want) == nil then return {} end

  local runs_dir = M.rex_agent_home .. "/runs"
  local matched, checked = {}, {}

  for _, p in ipairs(panes) do
    if type(p) == "table" and not p.server and safe_run_name(p.window) and not checked[p.window] then
      checked[p.window] = true
      local dir = runs_dir .. "/" .. p.window
      local meta = decode_json(read_file(dir .. "/meta.json"))
      if meta and type(meta.block) == "string" and want[meta.block] and not matched[meta.block] then
        matched[meta.block] = { dir = dir, meta = meta }
      end
    end
  end

  local unmatched = {}
  for block_id in pairs(want) do
    if not matched[block_id] then unmatched[block_id] = true end
  end
  if next(unmatched) == nil then return matched end

  local r = rex.exec({ "/bin/ls", "-1", runs_dir }, { timeout = 3 })
  if not r or not r.ok or r.timed_out or type(r.stdout) ~= "string" then return matched end

  for name in r.stdout:gmatch("[^\r\n]+") do
    if safe_run_name(name) and not checked[name] then
      checked[name] = true
      local dir = runs_dir .. "/" .. name
      local meta = decode_json(read_file(dir .. "/meta.json"))
      if meta and type(meta.block) == "string" and unmatched[meta.block] then
        matched[meta.block] = { dir = dir, meta = meta }
        unmatched[meta.block] = nil
        if next(unmatched) == nil then break end
      end
    end
  end
  return matched
end

-- One batched `muster --json list` call for active/blocked tasks whose run folder lacked a
-- title locally. Omits `--limit` so `muster` follows cursors past 500 tasks in one call.
-- Fails soft when muster is missing, unreachable, slow or returns bad JSON.
local function fetch_muster_titles(include_blocked)
  if type(M.muster) ~= "string" or M.muster == "" then return {} end
  local argv = { M.muster, "--json", "list", "--status", "in_progress" }
  if include_blocked then
    argv[#argv + 1] = "--status"
    argv[#argv + 1] = "blocked"
  end
  local r = rex.exec(argv, { cwd = "/", env = CLEAN_ENV, timeout = 5 })
  if not r or not r.ok or r.timed_out or type(r.stdout) ~= "string" then return {} end
  local doc = decode_json(r.stdout)
  if not doc or type(doc.tasks) ~= "table" then return {} end
  local titles = {}
  for _, t in ipairs(doc.tasks) do
    if type(t) == "table" and type(t.id) == "string" and type(t.title) == "string" then
      local title = clean_title(t.title)
      if title then titles[t.id] = title end
    end
  end
  return titles
end

-- Enriches picker `items` in place with each worker's Muster task id and title, leaving
-- order, ids, titles and non-task panes unchanged. `items[i]` corresponds to `panes[i]`.
function M.add_task_titles(items, panes)
  if type(items) ~= "table" or type(panes) ~= "table" or #panes == 0 then return end
  local runs = runs_for_panes(panes)

  local claims = {}
  local need_muster, need_blocked = false, false
  for i, pane in ipairs(panes) do
    local run = type(pane) == "table" and not pane.server and pane.block_id and runs[pane.block_id]
    if items[i] then
      -- A pane of another server carries its claim: its run folder is over there.
      local info = run and claim_from_run(run.dir, run.meta) or (not run and pane.claim)
      if info then
        claims[i] = info
        if not info.title then
          if info.status == nil then
            need_muster = true
          elseif info.status == "blocked" then
            need_muster = true
            need_blocked = true
          end
        end
      end
    end
  end

  local fetched = need_muster and fetch_muster_titles(need_blocked) or nil

  for i, info in pairs(claims) do
    local item = items[i]
    local title = info.title or (fetched and fetched[info.id])
    local task = title and (info.id .. " · " .. title) or info.id
    local rest = item.subtitle
    item.subtitle = (rest and rest ~= "") and (task .. "  — " .. rest) or task
    item.detail = info.status and (info.id .. " · " .. info.status) or info.id
  end
end

local function root_record(session_id, block_id)
  local ps = rex.call("block.method", { session_id = session_id, block_id = block_id,
                                        method = "program_status" })
  for _, r in ipairs((ps and ps.records) or {}) do
    if (r.id or "") == "" then return r end
  end
end

-- Every agent pane on the server: {session_id, session, window_id, window, block_id, app,
-- state, msg}, needing-you first, then by session and tab.
function M.agent_panes()
  local out = {}
  local list = rex.call("session.list", {}) or {}
  for _, s in ipairs(list.sessions or {}) do
    -- Reading another session needs this connection attached to it (409 otherwise): attach,
    -- read, and detach again, leaving sessions it was already attached to alone.
    local v = rex.call("session.view", { session_id = s.session_id })
    local attached = false
    if not v then
      local a = rex.call("session.attach", { session_id = s.session_id })
      v, attached = a and a.view, a ~= nil
    end
    for _, w in ipairs((v and v.windows) or {}) do
      for _, l in ipairs(w.layers or {}) do
        for _, b in ipairs(l.blocks or {}) do
          if b.creator_name == "com.superlogical.terminal" then
            local r = root_record(s.session_id, b.block_id)
            local app = r and AGENT_APPS[r.effective_app or r.app or ""]
            if app then
              out[#out + 1] = { session_id = s.session_id, session = v.label or s.label or "session",
                                window_id = w.window_id, window = w.label or "tab",
                                block_id = b.block_id, app = app, state = r.state or "idle",
                                msg = r.msg or "" }
            end
          end
        end
      end
    end
    if attached then rex.call("session.detach", { session_id = s.session_id }) end
  end
  table.sort(out, function(a, b)
    local ra, rb = RANK[a.state] or 9, RANK[b.state] or 9
    if ra ~= rb then return ra < rb end
    if a.session ~= b.session then return a.session < b.session end
    return a.window < b.window
  end)
  return out
end

-- Runs the Mac's `rex` CLI, against `server` (a host's label) or else the Mac's own server.
-- Returns its stdout, or nil and why.
local function rex_cli(server, args, timeout)
  local argv = { M.rex }
  if server then argv[#argv + 1] = "-S"; argv[#argv + 1] = server end
  for _, a in ipairs(args) do argv[#argv + 1] = a end
  local r, err = rex.exec(argv, { timeout = timeout })
  if r and r.timed_out then return nil, "no answer in " .. timeout .. " s" end
  if r and r.ok then return r.stdout or "" end
  local why = one_line(((r and r.stderr) or tostring(err)):match("[^\r\n]*"))
  return nil, why ~= "" and cap_utf8(why, MAX_TITLE_CHARS) or "rex failed"
end

-- `agent_panes` of another server, read by one `rex do` that the timeout can stop. rex.server()
-- can't: each of its calls may block for 10 s. Returns the panes, or nil and why.
local function remote_panes(server, timeout)
  local code = string.format("return loadfile(%q)('agents').agent_panes()", SOURCE)
  local out, why = rex_cli(server, { "do", "-e", code, "--json" }, timeout)
  if not out then return nil, why end
  -- Rex prints an empty Lua table as {}; any other object isn't a list of panes.
  local list = (out:match("^%s*%[") or out:match("^%s*{%s*}%s*$")) and decode_json(out)
  if not list then
    log("`rex do` on " .. (server or "the Mac") .. " answered with no list of panes: "
            .. cap_utf8(one_line(out), MAX_TITLE_CHARS))
    return nil, "rex gave no list of panes"
  end
  local panes = {}
  for _, p in ipairs(list) do
    if type(p) == "table" and type(p.session_id) == "string" and type(p.window_id) == "string"
        and type(p.block_id) == "string" then
      -- Another machine's text: keep control characters out of the rows.
      panes[#panes + 1] = { session_id = p.session_id, window_id = p.window_id,
                            block_id = p.block_id, session = one_line(p.session),
                            window = one_line(p.window), app = one_line(p.app),
                            state = one_line(p.state), msg = one_line(p.msg) }
    end
  end
  return panes
end

-- The last line of `s` that isn't blank, or nil. Line by line: an unanchored pattern for it
-- takes time in the square of each line's length.
local function last_line(s)
  local last
  for l in s:gmatch("[^\r\n]+") do
    if l:find("%S") then last = l end
  end
  return last
end

-- The Muster task of each worker on `host`, by its block id, from one `rex-agent --host` call:
-- Debian's run folders are on Debian. Its `task` column is "<id> <status>", with no title.
-- `--no-check` only reads them: checking panes waits 2 s for each worker whose pane is gone,
-- so two of those would outlast the call's limit.
local function remote_claims(host)
  local r, err = rex.exec({ M.rex_agent, "--host", host, "status", "--json", "--no-check" },
                          { cwd = "/", env = CLEAN_ENV, timeout = DEBIAN_CLAIMS_TIMEOUT })
  if not r or not r.ok or r.timed_out then
    local why = tostring(err)
    if r then why = r.timed_out and "no answer in time" or last_line(r.stderr or "") end
    log("no task ids from " .. host .. ": " .. cap_utf8(one_line(why), MAX_TITLE_CHARS))
    return {}
  end
  local claims, live = {}, {}
  for _, w in ipairs(decode_json(r.stdout) or {}) do
    if type(w) == "table" and type(w.block) == "string" and type(w.task) == "string" then
      local id, status = one_line(w.task):match("^(%S+) (%S+)$")
      -- A pane reused after a worker exited keeps the live worker's task.
      if id and not live[w.block] then
        live[w.block] = w.state ~= "exited"
        claims[w.block] = { id = id, status = status ~= "in_progress" and status or nil }
      end
    end
  end
  return claims
end

-- Debian's agent panes, each with its server and claim; or none, and why it wasn't reached.
local function debian_panes()
  local panes, why = remote_panes(M.debian, DEBIAN_PANES_TIMEOUT)
  if not panes then return {}, why end
  if #panes > 0 then
    local claims = remote_claims(M.debian)
    for _, p in ipairs(panes) do
      p.server, p.claim = M.debian, claims[p.block_id]
    end
  end
  return panes
end

-- The panes Agents: List and Go to… show: the Mac's, as `agent_panes` orders them, then
-- Debian's in the same order. Also returns the notes on what couldn't be read.
function M.all_panes(ctx)
  local panes, notes = nil, {}
  -- Run for another server's session, rex.call goes to that server, not to the Mac's.
  if ctx and ctx.server then
    local why
    panes, why = remote_panes(nil, LOCAL_PANES_TIMEOUT)
    if not panes then
      panes = {}
      notes[#notes + 1] = { title = "The Mac's agents weren't read", subtitle = why }
    end
  else
    panes = M.agent_panes()
  end
  if M.debian then
    local theirs, why = debian_panes()
    for _, p in ipairs(theirs) do panes[#panes + 1] = p end
    if why then
      notes[#notes + 1] = { title = host_name(M.debian) .. " wasn't reached", subtitle = why }
    end
  end
  return panes, notes
end

local function go_to(p, away)
  local focus = { session_id = p.session_id, block_id = p.block_id }
  if p.server or away then
    local out, why = rex_cli(p.server, { "api", "call", "session.focus_block",
                                         rex.json.encode(focus) }, DEBIAN_PANES_TIMEOUT)
    if not out then error("couldn't focus the pane: " .. why, 0) end
  else
    rex.call("session.focus_block", focus)
  end
  rex.client.queue("session.select", { session_id = p.session_id, window_id = p.window_id })
end

local function line(p)
  local session = p.server and (host_name(p.server) .. " › " .. p.session) or p.session
  return string.format("%s · %s · %s › %s", MARK[p.state] or p.state, p.app, session, p.window)
end

-- Builds the picker items for `panes`, enriched with Muster task titles where present,
-- keeping the order, ids and titles unchanged.
function M.picker_items(panes)
  local items = {}
  for i, p in ipairs(panes) do
    items[i] = { id = tostring(i), title = line(p), subtitle = p.msg or "",
                 icon = p.server and "server" or nil }
  end
  M.add_task_titles(items, panes)
  return items
end

rex.action{
  name = "agents_list",
  title = "Agents: List",
  category = "Agents",
  description = "Every Claude, Codex and Antigravity agent pane and its state, needing-you first",
  run = function(ctx, args)
    local panes, notes = M.all_panes(ctx)
    local items = M.picker_items(panes)
    local lines = {}
    for i, item in ipairs(items) do
      local ended = item.detail and item.detail:match(" · (.+)$")
      local sub = item.subtitle or ""
      local suffix = sub ~= "" and ("  — " .. sub) or ""
      if ended then suffix = suffix .. " [" .. ended .. "]" end
      lines[i] = item.title .. suffix
    end
    for _, n in ipairs(notes) do lines[#lines + 1] = n.title .. ": " .. n.subtitle end
    return table.concat(lines, "\n")
  end,
}

rex.action{
  name = "agents_go",
  title = "Agents: Go to…",
  category = "Agents",
  keywords = "claude codex agy worker blocked",
  run = function(ctx, args)
    local panes, notes = M.all_panes(ctx)
    if #panes == 0 then
      local n = notes[1]
      return n and ("no agents; " .. n.title .. ": " .. n.subtitle) or "no agents"
    end
    local room = MAX_PICKER_ITEMS - #notes
    if #panes > room then
      local capped = {}
      for i = 1, room do capped[i] = panes[i] end
      panes = capped
    end
    local items = M.picker_items(panes)
    for i, n in ipairs(notes) do
      items[#items + 1] = { id = "note-" .. i, title = n.title, subtitle = n.subtitle }
    end
    local pick = rex.ui.pick{ title = "Go to agent", items = items }
    if pick == nil then return end
    local p = panes[tonumber(pick)]
    if p then go_to(p, ctx.server) end
  end,
}

rex.action{
  name = "agents_next",
  title = "Agents: Next Needing You",
  category = "Agents",
  description = "Jump to the next blocked or errored agent, else the next finished one",
  run = function(ctx, args)
    local panes = M.agent_panes()
    local function cycle(states)
      local list = {}
      for _, p in ipairs(panes) do
        if states[p.state] then list[#list + 1] = p end
      end
      if #list == 0 then return nil end
      for i, p in ipairs(list) do
        if p.block_id == ctx.block_id then return list[i % #list + 1] end
      end
      return list[1]
    end
    local p = cycle({ blocked = true, error = true }) or cycle({ done = true })
    if not p then return "no agent needs you" end
    go_to(p)
    return line(p)
  end,
}

rex.action{
  name = "agents_spawn",
  title = "Agents: Spawn Worker…",
  category = "Agents",
  description = "Start a rex-agent worker in this session from a brief",
  run = function(ctx, args)
    local brief = rex.ui.input{ title = "Brief for the new worker",
                                placeholder = "What should it do? Goal, files, how to verify",
                                confirm = "Next" }
    if brief == nil or brief:match("^%s*$") then return end
    local role = rex.ui.pick{ title = "Model", items = {
      { id = "build", title = "build · Sonnet, high", subtitle = "well-scoped coding, fixes, tests" },
      { id = "deep", title = "deep · Opus, high", subtitle = "open-ended work, migrations, audits, review" },
      { id = "quick", title = "quick · Haiku, xhigh", subtitle = "lookups, sweeps, summaries, mechanical edits" },
      { id = "codex", title = "Codex", subtitle = "the model and effort your rex-agent config allows" },
      { id = "agy", title = "Antigravity (agy)", subtitle = "the model your rex-agent config allows" },
    } }
    if role == nil then return end
    local cwd
    local info = ctx.block_id and rex.call("block.method", { session_id = ctx.session_id,
                                                              block_id = ctx.block_id, method = "process" })
    if info then cwd = (info.foreground or {}).cwd or (info.child or {}).cwd end
    cwd = cwd or HOME
    local where = rex.ui.pick{ title = "Where", items = {
      { id = "here", title = "Here", subtitle = cwd },
      { id = "worktree", title = "New git worktree", subtitle = "a branch agent/<name> of " .. cwd },
    } }
    if where == nil then return end
    local argv = { M.rex_agent, "spawn", "--session", ctx.session_id, "--cwd", cwd }
    if role == "codex" or role == "agy" then
      argv[#argv + 1] = "--agent"; argv[#argv + 1] = role
    else
      argv[#argv + 1] = "--role"; argv[#argv + 1] = role
    end
    if where == "worktree" then argv[#argv + 1] = "--worktree" end
    argv[#argv + 1] = "-"
    -- A config action may run 30 s at most, and a spawn that makes a worktree can take
    -- longer: start it detached so it always finishes, and wait here only 20 s for its tab.
    local out, errs = {}, {}
    local h, err = rex.exec.start(argv, { cwd = cwd, stdin = true, detach = true,
      stdout = function(chunk) out[#out + 1] = chunk end,
      stderr = function(chunk) errs[#errs + 1] = chunk end })
    if not h then error("rex-agent didn't run: " .. tostring(err), 0) end
    h:write(brief)
    h:close_stdin()
    local r = h:wait(25)
    if r == nil then
      -- It may be asking another host about a pool (up to 12 s a host), or refused by one: its
      -- refusal then reaches no one here. `rex-agent status` shows whether the worker started.
      return "rex-agent spawn is still starting the worker; its tab will appear (a refusal, such as a full pool, isn't shown here: check `rex-agent status`)"
    end
    local stdout = table.concat(out)
    if not r.ok then error("rex-agent spawn failed: " .. table.concat(errs), 0) end
    local window = stdout:match('"window": "([^"]+)"')
    if window then rex.client.queue("session.select", { session_id = ctx.session_id, window_id = window }) end
    return stdout
  end,
}

-- rex-agent workers register `rex-agent resume NAME` (Program Resume Protocol, OSC 7577) so
-- that after a server restart Rex reopens each one with its hooks, model and env, instead of
-- the built-in claude/codex rules, which would drop them. The pane runs the wrapper; the
-- token is hidden from claude and codex so their own records can't replace it.
rex.set("resume.trust.rex-agent", {
  command = { M.rex_agent, "resume", rex.match.name },
})

-- `require` passes the module's name. `rex do agents.lua --action NAME` passes nothing,
-- and fails on a returned value JSON can't hold, so it gets none.
if ... then return M end
