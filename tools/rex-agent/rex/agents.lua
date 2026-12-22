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

local HOME = os.getenv("HOME") or ""

local M = {
  rex_agent = HOME .. "/.local/bin/rex-agent",
  rex_agent_home = HOME .. "/.claude/rex-agent",
  muster = HOME .. "/.local/bin/muster",
}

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
  if next(runs) == nil then return end

  local claims = {}
  local need_muster, need_blocked = false, false
  for i, pane in ipairs(panes) do
    local run = type(pane) == "table" and pane.block_id and runs[pane.block_id]
    if run and items[i] then
      local info = claim_from_run(run.dir, run.meta)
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

local function go_to(p)
  rex.call("session.focus_block", { session_id = p.session_id, block_id = p.block_id })
  rex.client.queue("session.select", { session_id = p.session_id, window_id = p.window_id })
end

local function line(p)
  return string.format("%s · %s · %s › %s", MARK[p.state] or p.state, p.app, p.session, p.window)
end

-- Builds the picker items for `panes`, enriched with Muster task titles where present,
-- keeping the order, ids and titles unchanged.
function M.picker_items(panes)
  local items = {}
  for i, p in ipairs(panes) do
    items[i] = { id = tostring(i), title = line(p), subtitle = p.msg or "" }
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
    local items = M.picker_items(M.agent_panes())
    local lines = {}
    for i, item in ipairs(items) do
      local ended = item.detail and item.detail:match(" · (.+)$")
      local sub = item.subtitle or ""
      local suffix = sub ~= "" and ("  — " .. sub) or ""
      if ended then suffix = suffix .. " [" .. ended .. "]" end
      lines[i] = item.title .. suffix
    end
    return table.concat(lines, "\n")
  end,
}

rex.action{
  name = "agents_go",
  title = "Agents: Go to…",
  category = "Agents",
  keywords = "claude codex agy worker blocked",
  run = function(ctx, args)
    local panes = M.agent_panes()
    if #panes == 0 then return "no agents" end
    if #panes > MAX_PICKER_ITEMS then
      local capped = {}
      for i = 1, MAX_PICKER_ITEMS do capped[i] = panes[i] end
      panes = capped
    end
    local items = M.picker_items(panes)
    local pick = rex.ui.pick{ title = "Go to agent", items = items }
    if pick == nil then return end
    go_to(panes[tonumber(pick)])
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
