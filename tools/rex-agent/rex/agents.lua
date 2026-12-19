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
-- With deploy/rex/muster.lua beside it, "Go to…" shows each worker's Muster task.

local HOME = os.getenv("HOME")

local M = {
  rex_agent = HOME .. "/.local/bin/rex-agent",
}

local has_muster, muster = pcall(require, "muster")

local AGENT_APPS = { ["claude-code"] = "Claude", codex = "Codex", antigravity = "Antigravity" }
local RANK = { blocked = 1, error = 2, done = 3, idle = 4, working = 5 }
local MARK = { blocked = "⚠︎ needs you", error = "✕ error", done = "✓ done",
               working = "… working", idle = "· idle" }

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

rex.action{
  name = "agents_list",
  title = "Agents: List",
  category = "Agents",
  description = "Every Claude, Codex and Antigravity agent pane and its state, needing-you first",
  run = function(ctx, args)
    local lines = {}
    for _, p in ipairs(M.agent_panes()) do
      lines[#lines + 1] = line(p) .. (p.msg ~= "" and ("  — " .. p.msg) or "")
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
    local items = {}
    for i, p in ipairs(panes) do
      items[#items + 1] = { id = tostring(i), title = line(p), subtitle = p.msg }
    end
    if has_muster and muster.add_task_titles then muster.add_task_titles(items, panes) end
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
