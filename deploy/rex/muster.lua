-- Muster actions for Rex's command palette (deploy/rex/README.md says how to load them):
--
--   muster_ready   Muster: Ready tasks…   pick a ready task and start a worker on it
--   muster_health  Muster: Health         the `muster doctor` checks that aren't ok
--   muster_inbox   Muster: Inbox          needs the notifier (roadmap R4), so only says so
--
-- and add_task_titles, which an agent picker calls to show each worker's task.
--
-- Rex for Mac runs this on the Mac, from its bundled server, even for a session on another
-- host, so commands are named by absolute path. An action has 30 seconds, not counting the
-- time a person takes at a prompt, so a spawn runs detached. Nothing here is called through
-- pcall: a prompt can't be asked from inside one.

local HOME = os.getenv("HOME")

local M = {
  muster = HOME .. "/.local/bin/muster",
  rex_agent = HOME .. "/.local/bin/rex-agent",
  rex_agent_home = HOME .. "/.claude/rex-agent",
  -- Where a project's checkout is looked for, as <dir>/<project key>, when the focused
  -- pane isn't in it.
  repo_dirs = { HOME .. "/Github" },
}

-- A claim or a project in the server's environment must not leak into these commands.
local CLEAN_ENV = {
  MUSTER_AGENT = false,
  MUSTER_TASK = false,
  MUSTER_TOKEN = false,
  MUSTER_PROJECT = false,
}

-- The most ready tasks asked for. A picker holds at most 2,000 items.
local READY_LIMIT = 500

local ALL = "*all" -- the picker row that lists every project; no task id looks like it

local PRESETS = {
  { id = "build", title = "build · Sonnet, high", subtitle = "well-scoped coding, fixes, tests" },
  { id = "deep", title = "deep · Opus, high", subtitle = "open-ended work, migrations, audits, review" },
  { id = "quick", title = "quick · Haiku, xhigh", subtitle = "lookups, sweeps, summaries, mechanical edits" },
}

local ICONS = { task = "document", bug = "code", epic = "folder", chore = "gear", question = "person" }

local function trim(s)
  return (s:gsub("^%s+", ""):gsub("%s+$", ""))
end

local function read_file(path)
  local f = io.open(path, "r")
  if not f then return nil end
  local text = f:read("*a")
  f:close()
  return text
end

local function exists(path)
  local f = io.open(path, "r")
  if f then f:close() end
  return f ~= nil
end

-- Runs `muster --json ...` in `dir` and returns the decoded document. `muster doctor` exits
-- non-zero when a check fails, so a document with `wanted` in it counts whatever the exit.
local function muster(args, dir, wanted)
  local argv = { M.muster, "--json" }
  for _, a in ipairs(args) do argv[#argv + 1] = a end
  local r, err = rex.exec(argv, { cwd = dir or "/", env = CLEAN_ENV, timeout = 10 })
  if not r then error("muster didn't run: " .. tostring(err), 0) end
  if r.timed_out then error("muster " .. args[1] .. " didn't answer within 10 s", 0) end
  local doc = rex.json.decode(r.stdout)
  if type(doc) == "table" and doc[wanted] ~= nil then return doc end
  local problem = rex.json.decode(r.stderr)
  local why = type(problem) == "table" and (problem.detail or problem.title) or trim(r.stderr)
  if type(why) ~= "string" or why == "" then why = trim(r.stdout):sub(1, 300) end
  if why == "" then why = "no output" end
  error("muster " .. args[1] .. " failed (exit " .. tostring(r.code) .. "): " .. why, 0)
end

local function git(dir, ...)
  local r = rex.exec({ "git", "-C", dir, ... }, { timeout = 5 })
  if r and r.ok then
    local out = trim(r.stdout)
    if out ~= "" then return out end
  end
end

-- The directory of the program in the action's pane. Nil for a session on another host,
-- whose paths mean nothing here.
local function pane_dir(ctx)
  if ctx.server or not ctx.block_id then return nil end
  local info = rex.call("block.method", { session_id = ctx.session_id, block_id = ctx.block_id,
                                          method = "process" })
  if not info then return nil end
  return (info.foreground or {}).cwd or (info.child or {}).cwd
end

-- ---------------------------------------------------------------- ready tasks

-- With no project named, `muster ready` lists the project of the repository it runs in,
-- and every project outside one.
local function ready_tasks(dir, project)
  local args = { "ready", "--limit", tostring(READY_LIMIT) }
  if project == "all" then
    dir = "/"
  elseif project then
    args[#args + 1] = "--project"
    args[#args + 1] = project
  end
  return muster(args, dir, "tasks").tasks
end

local function project_of_id(id)
  return id:match("^(.+)%-%d+$")
end

local function task_item(t)
  local project = project_of_id(t.id) or "?"
  return {
    id = t.id,
    title = t.id .. "  " .. t.title,
    subtitle = string.format("%s · P%d · %s · %s", project, t.priority, t.status, t.kind),
    detail = "P" .. t.priority,
    icon = ICONS[t.kind],
  }
end

local function pick_task(dir, project)
  while true do
    local tasks = ready_tasks(dir, project)
    local items, projects, seen = {}, 0, {}
    for _, t in ipairs(tasks) do
      items[#items + 1] = task_item(t)
      local p = project_of_id(t.id) or "?"
      if not seen[p] then seen[p], projects = true, projects + 1 end
    end
    -- A list of one project (or none) may be the pane's repository narrowing it.
    if project ~= "all" and projects <= 1 then
      items[#items + 1] = { id = ALL, title = "All projects…", icon = "globe" }
    elseif #items == 0 then
      items[1] = { id = "", title = "No task is ready", icon = "clock" }
    end
    local choice = rex.ui.pick{ title = "Ready tasks", placeholder = "Start a worker on…", items = items }
    if choice ~= ALL then
      if choice == nil or choice == "" then return nil end
      return choice
    end
    project = "all"
  end
end

-- One spelling for the forms a remote URL takes: git@host:a/b.git, ssh://git@host/a/b,
-- https://host/a/b/.
local function remote_key(url)
  local s, schemes = url:lower():gsub("^%a[%w+.%-]*://", "")
  s = s:gsub("^[^@/]+@", "")
  if schemes == 0 then
    s = s:gsub("^([^/:]+):", "%1/")
  else
    s = s:gsub("^([^/:]+):%d+/", "%1/")
  end
  return (s:gsub("/+$", ""):gsub("%.git$", ""))
end

-- The root of the checkout holding `dir`, if its origin or its path maps to `project`.
local function checkout_of(project, dir)
  local root = dir and git(dir, "rev-parse", "--show-toplevel")
  if not root then return nil end
  local origin = git(dir, "remote", "get-url", "origin")
  for _, repo in ipairs(project.repos or {}) do
    if repo.by == "remote" and origin and remote_key(repo.url) == remote_key(origin) then return root end
    if repo.by == "path" and repo.path == root then return root end
  end
end

-- A checkout of `key`'s repository on this machine: the pane's, else one in a known place.
local function find_checkout(key, here)
  for _, project in ipairs(muster({ "project", "list" }, "/", "projects").projects) do
    if project.key == key then
      local candidates = {}
      if here then candidates[#candidates + 1] = here end
      for _, d in ipairs(M.repo_dirs) do candidates[#candidates + 1] = d .. "/" .. key end
      for _, repo in ipairs(project.repos or {}) do
        if repo.by == "path" then candidates[#candidates + 1] = repo.path end
      end
      for _, c in ipairs(candidates) do
        local root = checkout_of(project, c)
        if root then return root end
      end
    end
  end
end

-- A linked worktree's main checkout, so a new worktree is made for the repository and not
-- named after another worker's worktree.
local function main_checkout(dir)
  local common = git(dir, "rev-parse", "--path-format=absolute", "--git-common-dir")
  return common and common:match("^(.+)/%.git$") or dir
end

-- The worker is named after its task; a later one on the same task gets -2, -3, … since
-- rex-agent refuses a name that has a run, and a branch agent/<name> that exists.
local function free_name(id, worktree, dir)
  local name, n = id, 1
  while exists(M.rex_agent_home .. "/runs/" .. name .. "/meta.json")
        or (worktree and git(dir, "rev-parse", "--verify", "--quiet", "refs/heads/agent/" .. name)) do
    n = n + 1
    name = id .. "-" .. n
  end
  return name
end

local function quoted(argv)
  local out = {}
  for i, a in ipairs(argv) do
    out[i] = a:match("^[%w_./:=@%-]+$") and a or ("'" .. a:gsub("'", "'\\''") .. "'")
  end
  return table.concat(out, " ")
end

local function start_worker(ctx, argv, dir, name)
  -- Output goes to a file, not a pipe: the pipe closes when this action returns, and a
  -- spawn still seeding its worktree would die on its next line of output.
  local log = M.rex_agent_home .. "/palette-" .. name .. ".log"
  local wrapped = { "/bin/sh", "-c", 'log=$1; shift; exec "$@" >"$log" 2>&1', "sh", log }
  for _, a in ipairs(argv) do wrapped[#wrapped + 1] = a end
  local h, err = rex.exec.start(wrapped, { cwd = dir, env = CLEAN_ENV, detach = true })
  if not h then error("rex-agent didn't run: " .. tostring(err), 0) end
  local r = h:wait(12)
  if r == nil then
    return "still starting " .. name .. "; its tab will appear (output: " .. log .. ")"
  end
  local out = read_file(log) or ""
  if not r.ok then
    out = trim(out)
    error("rex-agent spawn failed (exit " .. tostring(r.code) .. "): " ..
          (out ~= "" and out or "no output in " .. log), 0)
  end
  local window = out:match('"window": "([^"]+)"')
  if window and ctx.client_id then
    rex.client.queue("session.select", { session_id = ctx.session_id, window_id = window })
  end
  return "started " .. name
end

rex.action{
  name = "muster_ready",
  title = "Muster: Ready tasks…",
  category = "Muster",
  description = "Pick a ready Muster task and start a rex-agent worker on it in this session",
  keywords = "task queue spawn worker",
  args = {
    project = "string?",   -- a project key, or "all"
    id = "string?",        -- the task, instead of picking one
    preset = "string?",    -- build, deep or quick, instead of asking
    worktree = "boolean?", -- instead of asking
    dir = "string?",       -- the checkout to start in, instead of finding it
    text = "boolean?",     -- only return the list as text
    dry_run = "boolean?",  -- return the command instead of running it
  },
  run = function(ctx, args)
    local here = pane_dir(ctx)
    if args.text then
      local lines = {}
      for _, t in ipairs(ready_tasks(here, args.project)) do
        local item = task_item(t)
        lines[#lines + 1] = item.title .. "  [" .. item.subtitle .. "]"
      end
      return #lines > 0 and table.concat(lines, "\n") or "no task is ready"
    end
    if ctx.server and not args.dry_run then
      error("Workers start on this Mac, and this session is on " .. tostring(ctx.server) ..
            ". Run this from a session on the Mac, or `rex-agent --host HOST spawn --task ID`.", 0)
    end

    local id = args.id or pick_task(here, args.project)
    if not id then return end
    local key = project_of_id(id)
    if not key then error("not a task id: " .. id, 0) end

    local preset = args.preset or rex.ui.pick{ title = "Model for " .. id, items = PRESETS }
    if not preset then return end
    if preset ~= "build" and preset ~= "deep" and preset ~= "quick" then
      error("preset is build, deep or quick, not " .. preset, 0)
    end

    local dir = args.dir or find_checkout(key, here)
    if not dir then
      local typed = rex.ui.input{ title = "Folder of " .. key .. "'s repository",
                                  value = HOME .. "/", confirm = "Use this folder" }
      if not typed then return end
      dir = trim(typed):gsub("^~", HOME)
      if not git(dir, "rev-parse", "--show-toplevel") then
        error(dir .. " isn't in a git repository", 0)
      end
    end

    local worktree = args.worktree
    if worktree == nil then
      local where = rex.ui.pick{ title = "Where", items = {
        { id = "worktree", title = "New git worktree", subtitle = "of " .. main_checkout(dir),
          icon = "branch" },
        { id = "here", title = "Here", subtitle = dir, icon = "folder" },
      } }
      if not where then return end
      worktree = where == "worktree"
    end
    if worktree then dir = main_checkout(dir) end

    local name = free_name(id, worktree, dir)
    local argv = { M.rex_agent, "spawn", "--task", id, "--name", name, "--role", preset, "--cwd", dir }
    if ctx.session_id and not ctx.server then
      argv[#argv + 1] = "--session"
      argv[#argv + 1] = ctx.session_id
    end
    if worktree then argv[#argv + 1] = "--worktree" end
    if args.dry_run then return "would run: " .. quoted(argv) end
    return start_worker(ctx, argv, dir, name)
  end,
}

-- ---------------------------------------------------------------- health and inbox

local LEVELS = { fail = 1, warn = 2 }

rex.action{
  name = "muster_health",
  title = "Muster: Health",
  category = "Muster",
  description = "The `muster doctor` checks that aren't ok",
  keywords = "doctor status server backup",
  args = { text = "boolean?" },
  run = function(ctx, args)
    local checks = muster({ "doctor" }, "/", "checks").checks
    local bad = {}
    for _, c in ipairs(checks) do
      if c.level ~= "ok" then bad[#bad + 1] = c end
    end
    table.sort(bad, function(a, b)
      local la, lb = LEVELS[a.level] or 3, LEVELS[b.level] or 3
      if la ~= lb then return la < lb end
      return a.check < b.check
    end)
    local summary = #bad == 0 and string.format("All %d checks are ok", #checks)
      or string.format("%d of %d checks aren't ok", #bad, #checks)
    if args.text then
      local lines = { summary }
      for _, c in ipairs(bad) do lines[#lines + 1] = c.level .. "  " .. c.check .. "  " .. c.detail end
      return table.concat(lines, "\n")
    end
    local items = {}
    for _, c in ipairs(bad) do
      items[#items + 1] = { id = c.check, title = c.check, subtitle = c.detail, detail = c.level,
                            icon = c.level == "fail" and "server" or "clock" }
    end
    if #items == 0 then items[1] = { id = "ok", title = summary, icon = "star" } end
    rex.ui.pick{ title = "Muster: " .. summary, items = items }
  end,
}

local NO_INBOX = "Muster has no inbox yet: it needs the notifier (roadmap R4)"

rex.action{
  name = "muster_inbox",
  title = "Muster: Inbox",
  category = "Muster",
  description = "Not built yet: needs the notifier (roadmap R4)",
  keywords = "notices",
  args = { text = "boolean?" },
  run = function(ctx, args)
    if args.text then return NO_INBOX end
    rex.ui.pick{ title = "Muster: Inbox", items = { { id = "r4", title = NO_INBOX, icon = "clock" } } }
  end,
}

-- ---------------------------------------------------------------- task titles

-- The task a worker was started on, from its `rex-agent status --json` entry: the entry's
-- `task` once rex-agent reports one (roadmap R5), else the run's muster.json. Only the id
-- is taken from that file, which also holds the claim's token.
local function task_of(worker)
  local task = worker.task
  if type(task) == "table" then return task.id, task.title end
  if type(task) == "string" then return task:match("^%S+") end
  local text = read_file(M.rex_agent_home .. "/runs/" .. worker.name .. "/muster.json")
  local claim = text and rex.json.decode(text)
  return claim and claim.task
end

-- The title heads the brief rex-agent wrote from the task: "# <id>: <title>".
local function brief_title(name, id)
  local f = io.open(M.rex_agent_home .. "/runs/" .. name .. "/task.md", "r")
  if not f then return nil end
  local line = f:read("*l") or ""
  f:close()
  local head = "# " .. id .. ": "
  if line:sub(1, #head) == head then return line:sub(#head + 1) end
end

-- Puts each worker's task on its row of an agent picker: `items[i]` is the picker item for
-- the pane `panes[i]`, a table with `block_id`. Does nothing if rex-agent can't be asked.
function M.add_task_titles(items, panes)
  local r = rex.exec({ M.rex_agent, "status", "--json" }, { env = CLEAN_ENV, timeout = 8 })
  local workers = r and r.ok and rex.json.decode(r.stdout)
  if type(workers) ~= "table" then return end
  local by_block = {}
  for _, w in ipairs(workers) do
    if w.block then by_block[w.block] = w end
  end
  for i, pane in ipairs(panes) do
    local w, item = by_block[pane.block_id], items[i]
    local id, title
    if w and item then id, title = task_of(w) end
    if id then
      title = title or brief_title(w.name, id)
      local task = title and (id .. " · " .. title) or id
      local rest = item.subtitle
      item.subtitle = (rest and rest ~= "") and (task .. "  — " .. rest) or task
      item.detail = id
    end
  end
end

-- `require` passes the module's name. `rex do muster.lua --action NAME` passes nothing,
-- and fails on a returned value JSON can't hold, so it gets none.
if ... then return M end
