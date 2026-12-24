"""Tests of tools/rex-agent/rex/agents.lua: Muster task titles in the Rex agent picker
("Agents: Go to…") and `agents_list`, against fixture run folders (GitHub #265), and Debian's
agents beside the Mac's, against fixture `rex` and `rex-agent` calls (GitHub #653).

Runs the real Lua module with a lightweight `rex` API harness using:
  1. Lua 5.1 (`luajit` or `lua5.1`), when on PATH; else
  2. Rex's own embedded Lua 5.1 via `rex config check` (used on CI's Linux runners); else
  3. Any other `lua` binary on PATH.
When `CI=true` or `MUSTER_REQUIRE_LUA=1`, missing all of them fails instead of skipping.

Also checks `rex config check` against scratch configs loading `agents.lua` standalone
and alongside `deploy/rex/muster.lua`.

Run: python3 -I -B -m unittest discover -s tools -p 'test_rex_agent*.py' -v
"""

import json
import os
import shutil
import subprocess
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.dirname(HERE)
AGENTS_LUA = os.path.join(HERE, "rex-agent", "rex", "agents.lua")
MUSTER_LUA = os.path.join(REPO, "deploy", "rex", "muster.lua")


def ci_or_required(environ=None):
    env = os.environ if environ is None else environ
    return env.get("CI", "").lower() in ("true", "1") or env.get("MUSTER_REQUIRE_LUA") == "1"


def find_rex(which=shutil.which):
    """The `rex` CLI, either on PATH or in Rex for Mac's bundled server."""
    p = which("rex")
    if p:
        return p
    bundled = os.path.expanduser(
        "~/Library/Application Support/com.superlogical.rex/"
        "RexServer/Versions/Current/Rex Server.app/Contents/MacOS/rex"
    )
    if os.path.isfile(bundled) and os.access(bundled, os.X_OK):
        return bundled
    return None


def find_lua_runner(which=shutil.which, find_rex_fn=None):
    """Choose how to execute the Lua test harness: `(kind, path)` or `None`.

    Prefers Lua 5.1 (`luajit`, `lua5.1`), then Rex's embedded Lua 5.1 (`rex config check`),
    then any other `lua` interpreter on PATH.
    """
    if find_rex_fn is None:
        find_rex_fn = lambda: find_rex(which=which)
    for name in ("luajit", "lua5.1"):
        p = which(name)
        if p:
            return ("lua", p)
    rex = find_rex_fn()
    if rex:
        return ("rex", rex)
    for name in ("lua5.4", "lua5.3", "lua"):
        p = which(name)
        if p:
            return ("lua", p)
    return None


def resolve_runner_or_skip(which=shutil.which, find_rex_fn=None, environ=None):
    """Return `(kind, path)` or fail (in CI / MUSTER_REQUIRE_LUA) / skip (locally)."""
    runner = find_lua_runner(which=which, find_rex_fn=find_rex_fn)
    if runner:
        return runner
    msg = "no Lua interpreter (luajit/lua) or rex binary found"
    if ci_or_required(environ):
        raise AssertionError(f"{msg} (CI=true / MUSTER_REQUIRE_LUA=1 forbids skipping)")
    raise unittest.SkipTest(f"{msg} (set CI=true or MUSTER_REQUIRE_LUA=1 to fail)")


# Pure Lua 5.1 test harness: implements the `rex` global (json, exec, call, client, ui,
# action, set, match) and runs a JSON-described test scenario against tools/rex-agent/rex/agents.lua.
# Works identically under standalone Lua CLI (`arg[1..3]`) and under `rex config check`
# (`_G.__REX_TEST_*` globals).
LUA_HARNESS = r"""
local scenario_path = _G.__REX_TEST_SCENARIO or (arg and arg[1])
local agents_path = _G.__REX_TEST_AGENTS or (arg and arg[2])
local result_path = _G.__REX_TEST_RESULT or (arg and arg[3])

-- ---------------------------------------------------------------- minimal RFC 8259 JSON

local json = {}

local function encode_str(s)
  return '"' .. s:gsub('[%z\1-\31\\"]', function(c)
    if c == '\\' then return '\\\\'
    elseif c == '"' then return '\\"'
    elseif c == '\n' then return '\\n'
    elseif c == '\r' then return '\\r'
    elseif c == '\t' then return '\\t'
    elseif c == '\b' then return '\\b'
    elseif c == '\f' then return '\\f'
    else return string.format('\\u%04x', string.byte(c)) end
  end) .. '"'
end

local ARRAY_MT = {}
local function array(t) return setmetatable(t or {}, ARRAY_MT) end

local function is_array(t)
  if getmetatable(t) == ARRAY_MT then return true end
  local n = 0
  for k in pairs(t) do
    if type(k) ~= "number" or k <= 0 or math.floor(k) ~= k then return false end
    if k > n then n = k end
  end
  return n == #t and n > 0
end

function json.encode(v)
  local tv = type(v)
  if v == nil then return "null"
  elseif tv == "boolean" then return v and "true" or "false"
  elseif tv == "number" then return tostring(v)
  elseif tv == "string" then return encode_str(v)
  elseif tv == "table" then
    if is_array(v) then
      local out = {}
      for i = 1, #v do out[i] = json.encode(v[i]) end
      return "[" .. table.concat(out, ",") .. "]"
    else
      local out = {}
      for k, val in pairs(v) do
        out[#out + 1] = encode_str(tostring(k)) .. ":" .. json.encode(val)
      end
      return "{" .. table.concat(out, ",") .. "}"
    end
  end
  return "null"
end

function json.decode(str)
  if type(str) ~= "string" then return nil, "not a string" end
  local pos, len = 1, #str

  local function skip_ws()
    local _, e = str:find("^[ \t\r\n]*", pos)
    pos = (e or pos - 1) + 1
  end

  local parse_val

  local function parse_str()
    pos = pos + 1 -- skip opening "
    local out = {}
    while pos <= len do
      local c = str:sub(pos, pos)
      if c == '"' then
        pos = pos + 1
        return table.concat(out)
      elseif c == '\\' then
        pos = pos + 1
        local esc = str:sub(pos, pos)
        if esc == '"' or esc == '\\' or esc == '/' then out[#out + 1] = esc; pos = pos + 1
        elseif esc == 'n' then out[#out + 1] = '\n'; pos = pos + 1
        elseif esc == 'r' then out[#out + 1] = '\r'; pos = pos + 1
        elseif esc == 't' then out[#out + 1] = '\t'; pos = pos + 1
        elseif esc == 'b' then out[#out + 1] = '\b'; pos = pos + 1
        elseif esc == 'f' then out[#out + 1] = '\f'; pos = pos + 1
        elseif esc == 'u' then
          local hex = str:sub(pos + 1, pos + 4)
          local code = tonumber(hex, 16)
          if not code then error("bad unicode escape") end
          if code < 128 then
            out[#out + 1] = string.char(code)
          elseif code < 2048 then
            out[#out + 1] = string.char(192 + math.floor(code / 64), 128 + (code % 64))
          else
            out[#out + 1] = string.char(
              224 + math.floor(code / 4096),
              128 + (math.floor(code / 64) % 64),
              128 + (code % 64)
            )
          end
          pos = pos + 5
        else
          error("bad escape: " .. tostring(esc))
        end
      else
        local next_s = str:find('[\\"]', pos)
        if not next_s then error("unterminated string") end
        out[#out + 1] = str:sub(pos, next_s - 1)
        pos = next_s
      end
    end
    error("unterminated string")
  end

  local function parse_num()
    local s, e = str:find("^%-?%d+%.?%d*[eE]?[%+%-]?%d*", pos)
    if not s then error("bad number") end
    local n = tonumber(str:sub(s, e))
    if not n then error("bad number") end
    pos = e + 1
    return n
  end

  local function parse_arr()
    pos = pos + 1
    local arr = {}
    skip_ws()
    if str:sub(pos, pos) == ']' then pos = pos + 1; return arr end
    while true do
      skip_ws()
      arr[#arr + 1] = parse_val()
      skip_ws()
      local c = str:sub(pos, pos)
      if c == ']' then pos = pos + 1; return arr end
      if c ~= ',' then error("expected , or ]") end
      pos = pos + 1
    end
  end

  local function parse_obj()
    pos = pos + 1
    local obj = {}
    skip_ws()
    if str:sub(pos, pos) == '}' then pos = pos + 1; return obj end
    while true do
      skip_ws()
      if str:sub(pos, pos) ~= '"' then error("expected string key") end
      local k = parse_str()
      skip_ws()
      if str:sub(pos, pos) ~= ':' then error("expected :") end
      pos = pos + 1
      skip_ws()
      obj[k] = parse_val()
      skip_ws()
      local c = str:sub(pos, pos)
      if c == '}' then pos = pos + 1; return obj end
      if c ~= ',' then error("expected , or }") end
      pos = pos + 1
    end
  end

  parse_val = function()
    skip_ws()
    local c = str:sub(pos, pos)
    if c == '"' then return parse_str()
    elseif c == '{' then return parse_obj()
    elseif c == '[' then return parse_arr()
    elseif c == 't' and str:sub(pos, pos + 3) == 'true' then pos = pos + 4; return true
    elseif c == 'f' and str:sub(pos, pos + 4) == 'false' then pos = pos + 5; return false
    elseif c == 'n' and str:sub(pos, pos + 3) == 'null' then pos = pos + 4; return nil
    elseif c:match("[%-%d]") then return parse_num()
    else error("unexpected char at " .. pos .. ": " .. tostring(c)) end
  end

  local ok, val = pcall(function()
    local v = parse_val()
    skip_ws()
    if pos <= len then error("trailing data") end
    return v
  end)
  if not ok then return nil, val end
  return val
end

local real_print = print

local function write_result(payload)
  local encoded = json.encode(payload)
  if result_path then
    local out = assert(io.open(result_path, "w"))
    out:write(encoded)
    out:close()
  else
    real_print(encoded)
  end
end

-- ---------------------------------------------------------------- mock rex runtime

-- When running inside `rex config check`, use Rex's real `rex.json.decode` so JSON
-- parsing is tested against the actual Rex binary.
local real_rex = rex
local decode_fn = (real_rex and real_rex.json and real_rex.json.decode) or json.decode

local f = assert(io.open(scenario_path, "r"))
local scenario = assert(decode_fn(f:read("*a")))
f:close()

local actions = {}
local settings = {}
local exec_calls = array()
local pick_calls = array()
local api_calls = array()
local client_calls = array()
local log_calls = array()

print = function(msg) log_calls[#log_calls + 1] = msg end

rex = {
  json = { decode = decode_fn, encode = json.encode },
  -- From an action, rex.log reaches no log; print reaches the server's (#732).
  log = function() end,
  match = { name = "<name>" },
  action = function(spec) actions[spec.name] = spec end,
  set = function(k, v) settings[k] = v end,
  client = {
    queue = function(method, args)
      client_calls[#client_calls + 1] = { method = method, args = args }
    end,
  },
  ui = {
    pick = function(opts)
      pick_calls[#pick_calls + 1] = opts
      return scenario.pick_return
    end,
    input = function(opts)
      return scenario.input_return
    end,
  },
  call = function(method, args)
    api_calls[#api_calls + 1] = { method = method, args = args }
    if method == "session.list" then
      return { sessions = scenario.sessions or {} }
    elseif method == "session.view" then
      return (scenario.views or {})[args.session_id]
    elseif method == "session.attach" then
      local v = (scenario.attach_views or {})[args.session_id]
      if v then return { view = v } end
      return nil
    elseif method == "session.detach" then
      return { ok = true }
    elseif method == "block.method" and args.method == "program_status" then
      return (scenario.program_status or {})[args.block_id]
    elseif method == "session.focus_block" then
      return { ok = true }
    end
    return nil
  end,
  exec = function(argv, opts)
    exec_calls[#exec_calls + 1] = { argv = argv, opts = opts or {} }
    local prog = argv[1]
    if prog == "/fake/bin/rex" then
      -- Keyed by the server and the subcommand: "debian do", "debian api", "local do".
      local server, verb = "local", argv[2]
      if argv[2] == "-S" then server, verb = argv[3], argv[4] end
      local ov = (scenario.rex_exec or {})[server .. " " .. verb]
      if ov then return ov end
      return nil, "unexpected rex call: " .. server .. " " .. verb
    end
    if prog == "/fake/bin/rex-agent" then
      if scenario.status_exec then return scenario.status_exec end
      return nil, "unexpected rex-agent call"
    end
    if prog == "/bin/ls" then
      if scenario.ls_override then
        local ov = scenario.ls_override
        if ov.missing then return nil, ov.err or "no such file" end
        return ov
      end
      local dir = argv[3]
      local entries = (scenario.ls_entries or {})[dir]
      if entries == nil then
        return { ok = false, code = 1, stdout = "", stderr = "No such file or directory" }
      end
      return { ok = true, code = 0, stdout = table.concat(entries, "\n") .. (#entries > 0 and "\n" or ""), stderr = "" }
    end
    if scenario.muster_exec then
      local ov = scenario.muster_exec
      if ov.missing then return nil, ov.err or "no such file" end
      return ov
    end
    return nil, "unexpected exec: " .. tostring(prog)
  end,
}

-- Block os.execute and io.popen just like Rex's Lua 5.1 sandbox does.
os.execute = function() error("os.execute is disabled in Rex") end
io.popen = function() error("io.popen is disabled in Rex") end

local chunk = assert(loadfile(agents_path))
if scenario.mode == "script_return" then
  local ret = chunk()
  write_result({ returned_nil = (ret == nil) })
  return
end

local M = assert(chunk("agents"))
if scenario.rex_agent_home ~= nil then M.rex_agent_home = scenario.rex_agent_home end
if scenario.muster_bin ~= nil then M.muster = scenario.muster_bin end
M.rex, M.rex_agent = "/fake/bin/rex", "/fake/bin/rex-agent"
M.debian = scenario.debian -- off unless a scenario names it

local result = nil
if scenario.mode == "picker_items" then
  result = M.picker_items(scenario.panes or {})
elseif scenario.mode == "add_task_titles" then
  local items = scenario.items or {}
  M.add_task_titles(items, scenario.panes or {})
  result = items
elseif scenario.mode == "action" then
  local act = assert(actions[scenario.action_name], "unknown action: " .. tostring(scenario.action_name))
  if scenario.expect_error then
    local ok, err = pcall(act.run, scenario.ctx or {}, scenario.args or {})
    result = { ok = ok, error = tostring(err) }
  else
    result = act.run(scenario.ctx or {}, scenario.args or {})
  end
elseif scenario.mode == "run_code" then
  result = assert((loadstring or load)(scenario.code))()
else
  error("unknown mode: " .. tostring(scenario.mode))
end

write_result({
  result = result,
  exec_calls = exec_calls,
  pick_calls = pick_calls,
  api_calls = api_calls,
  client_calls = client_calls,
  log_calls = log_calls,
  has_resume_rule = settings["resume.trust.rex-agent"] ~= nil,
})
"""


def execute_harness(runner, tmpdir, harness_path, scenario_path, agents_path=None):
    """Run `LUA_HARNESS` via either a standalone Lua binary or `rex config check`."""
    if agents_path is None:
        agents_path = AGENTS_LUA
    kind, bin_path = runner
    result_path = os.path.join(tmpdir, "result.json")
    if os.path.exists(result_path):
        os.unlink(result_path)
    if kind == "lua":
        cmd = [bin_path, harness_path, scenario_path, agents_path, result_path]
    elif kind == "rex":
        wrapper = os.path.join(tmpdir, "rex_runner.lua")
        with open(wrapper, "w") as f:
            f.write(
                f"__REX_TEST_SCENARIO = {json.dumps(scenario_path)}\n"
                f"__REX_TEST_AGENTS = {json.dumps(agents_path)}\n"
                f"__REX_TEST_RESULT = {json.dumps(result_path)}\n"
                f"assert(loadfile({json.dumps(harness_path)}))()\n"
            )
        cmd = [bin_path, "config", "check", wrapper]
    else:
        raise ValueError(f"unknown runner kind: {kind!r}")

    p = subprocess.run(cmd, capture_output=True, text=True, timeout=15)
    if p.returncode != 0:
        raise AssertionError(
            f"Lua runner ({kind}: {bin_path}) exited {p.returncode}:\n"
            f"stdout: {p.stdout}\nstderr: {p.stderr}"
        )
    if not os.path.isfile(result_path):
        raise AssertionError(
            f"Lua runner ({kind}: {bin_path}) produced no result file:\n"
            f"stdout: {p.stdout}\nstderr: {p.stderr}"
        )
    with open(result_path) as f:
        return json.load(f)


class RunnerSelectionTest(unittest.TestCase):
    def test_prefers_lua51_then_rex_then_other_lua(self):
        # CI runners lack luajit/lua but have rex: rex must be chosen.
        self.assertEqual(
            find_lua_runner(which=lambda _: None, find_rex_fn=lambda: "/usr/bin/rex"),
            ("rex", "/usr/bin/rex"),
        )
        # Prefer Lua 5.1 (luajit/lua5.1) over rex, and rex over Lua 5.4.
        self.assertEqual(
            find_lua_runner(
                which=lambda n: "/bin/luajit" if n == "luajit" else None,
                find_rex_fn=lambda: "/usr/bin/rex",
            ),
            ("lua", "/bin/luajit"),
        )
        self.assertEqual(
            find_lua_runner(
                which=lambda n: "/bin/lua5.4" if n == "lua5.4" else None,
                find_rex_fn=lambda: "/usr/bin/rex",
            ),
            ("rex", "/usr/bin/rex"),
        )
        self.assertEqual(
            find_lua_runner(
                which=lambda n: "/bin/lua" if n == "lua" else None,
                find_rex_fn=lambda: None,
            ),
            ("lua", "/bin/lua"),
        )

    def test_ci_fails_instead_of_skipping_when_no_lua_or_rex(self):
        with self.assertRaises(AssertionError):
            resolve_runner_or_skip(
                which=lambda _: None,
                find_rex_fn=lambda: None,
                environ={"CI": "true"},
            )
        with self.assertRaises(AssertionError):
            resolve_runner_or_skip(
                which=lambda _: None,
                find_rex_fn=lambda: None,
                environ={"MUSTER_REQUIRE_LUA": "1"},
            )
        with self.assertRaises(unittest.SkipTest):
            resolve_runner_or_skip(
                which=lambda _: None,
                find_rex_fn=lambda: None,
                environ={},
            )


class AgentsLuaTest(unittest.TestCase):
    runner = None

    @classmethod
    def setUpClass(cls):
        cls.runner = resolve_runner_or_skip()

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.home = os.path.join(self.tmp.name, "rex-agent-home")
        self.runs = os.path.join(self.home, "runs")
        os.makedirs(self.runs)
        self.harness = os.path.join(self.tmp.name, "harness.lua")
        with open(self.harness, "w") as f:
            f.write(LUA_HARNESS)

    def tearDown(self):
        self.tmp.cleanup()

    def write_run(self, name, meta=None, muster=None, task_md=None, raw_muster=None):
        d = os.path.join(self.runs, name)
        os.makedirs(d, exist_ok=True)
        if meta is not None:
            with open(os.path.join(d, "meta.json"), "w") as f:
                json.dump(meta, f)
        if raw_muster is not None:
            with open(os.path.join(d, "muster.json"), "w") as f:
                f.write(raw_muster)
        elif muster is not None:
            with open(os.path.join(d, "muster.json"), "w") as f:
                json.dump(muster, f)
        if task_md is not None:
            with open(os.path.join(d, "task.md"), "w") as f:
                f.write(task_md)
        return d

    def run_lua(self, scenario, runner=None):
        scenario = dict(scenario)
        scenario.setdefault("rex_agent_home", self.home)
        scenario.setdefault("muster_bin", "/fake/bin/muster")
        if "ls_entries" not in scenario and os.path.isdir(self.runs):
            scenario["ls_entries"] = {self.runs: sorted(os.listdir(self.runs))}
        spath = os.path.join(self.tmp.name, "scenario.json")
        with open(spath, "w") as f:
            json.dump(scenario, f)
        return execute_harness(runner or self.runner, self.tmp.name, self.harness, spath)

    def pane(self, block_id, window, state="working", app="Claude", session="agents", msg="", **extra):
        p = {
            "session_id": "s-" + session,
            "session": session,
            "window_id": "w-" + window,
            "window": window,
            "block_id": block_id,
            "app": app,
            "state": state,
            "msg": msg,
        }
        p.update(extra)
        return p

    def test_active_claim_shows_id_and_title_from_task_md_with_zero_subprocesses(self):
        secret = "tok_super_secret_claim_token_987654"
        self.write_run(
            "m-picker-title",
            meta={"name": "m-picker-title", "block": "b1", "muster": {"task": "muster-28", "token": secret}},
            muster={"task": "muster-28", "token": secret, "agent": "m-picker-title"},
            task_md="# muster-28: P4-picker: the Rex agent picker shows the task's title\n\nBody.\n",
        )
        out = self.run_lua({
            "mode": "picker_items",
            "panes": [self.pane("b1", "m-picker-title", app="Antigravity")],
        })
        items = out["result"]
        self.assertEqual(len(items), 1)
        self.assertEqual(items[0]["id"], "1")
        self.assertEqual(items[0]["title"], "… working · Antigravity · agents › m-picker-title")
        self.assertEqual(
            items[0]["subtitle"],
            "muster-28 · P4-picker: the Rex agent picker shows the task's title",
        )
        self.assertEqual(items[0]["detail"], "muster-28")
        # Fast path matched by window name + block_id: zero /bin/ls and zero muster calls.
        self.assertEqual(out["exec_calls"], [])
        self.assertNotIn(secret, json.dumps(out))

    def test_preserves_existing_pane_message_after_task_title(self):
        self.write_run(
            "m-relay",
            meta={"name": "m-relay", "block": "b1"},
            muster={"task": "uwb-17", "token": "tok"},
            task_md="# uwb-17: Fix the relay\n",
        )
        out = self.run_lua({
            "mode": "picker_items",
            "panes": [self.pane("b1", "m-relay", state="blocked", msg="Approve bash command")],
        })
        item = out["result"][0]
        self.assertEqual(item["subtitle"], "uwb-17 · Fix the relay  — Approve bash command")
        self.assertEqual(item["detail"], "uwb-17")
        self.assertEqual(out["exec_calls"], [])

    def test_split_panes_and_renamed_tabs_match_by_block_id_in_one_ls_scan(self):
        self.write_run(
            "w-alpha",
            meta={"name": "w-alpha", "block": "b1"},
            muster={"task": "uwb-1", "token": "t1"},
            task_md="# uwb-1: First split task\n",
        )
        self.write_run(
            "w-beta",
            meta={"name": "w-beta", "block": "b2"},
            muster={"task": "uwb-2", "token": "t2"},
            task_md="# uwb-2: Second split task\n",
        )
        self.write_run(
            "w-unrelated",
            meta={"name": "w-unrelated", "block": "b99"},
            muster={"task": "uwb-99", "token": "t99"},
            task_md="# uwb-99: Other run\n",
        )
        out = self.run_lua({
            "mode": "picker_items",
            "panes": [
                self.pane("b1", "main"),
                self.pane("b2", "main"),
                self.pane("b3", "scratch", msg="interactive session"),
            ],
        })
        items = out["result"]
        self.assertEqual(items[0]["subtitle"], "uwb-1 · First split task")
        self.assertEqual(items[0]["detail"], "uwb-1")
        self.assertEqual(items[1]["subtitle"], "uwb-2 · Second split task")
        self.assertEqual(items[1]["detail"], "uwb-2")
        # Non-worker pane is untouched.
        self.assertEqual(items[2]["subtitle"], "interactive session")
        self.assertNotIn("detail", items[2])
        # Exactly one /bin/ls scan and zero muster calls.
        self.assertEqual(len(out["exec_calls"]), 1)
        self.assertEqual(out["exec_calls"][0]["argv"], ["/bin/ls", "-1", self.runs])

    def test_tab_name_match_requires_matching_block_id(self):
        # Stale run with the same tab name as a new pane must not be matched when block_id differs.
        self.write_run(
            "reused-tab",
            meta={"name": "reused-tab", "block": "b-stale"},
            muster={"task": "uwb-stale"},
            task_md="# uwb-stale: Old worker title\n",
        )
        self.write_run(
            "actual-run",
            meta={"name": "actual-run", "block": "b-real"},
            muster={"task": "uwb-real"},
            task_md="# uwb-real: Real worker title\n",
        )
        out = self.run_lua({
            "mode": "picker_items",
            "panes": [
                self.pane("b-plain", "reused-tab", msg="fresh shell"),
                self.pane("b-real", "reused-tab"),
            ],
        })
        items = out["result"]
        self.assertEqual(items[0]["subtitle"], "fresh shell")
        self.assertNotIn("detail", items[0])
        self.assertEqual(items[1]["subtitle"], "uwb-real · Real worker title")
        self.assertEqual(items[1]["detail"], "uwb-real")

    def test_unsafe_run_names_cannot_escape_runs_directory(self):
        # Plant decoy run metadata at <rex_agent_home>/meta.json (runs/..) and
        # <rex_agent_home>/outside/meta.json (runs/../outside) matching block "b-escape".
        for decoy in (self.home, os.path.join(self.home, "outside")):
            os.makedirs(decoy, exist_ok=True)
            with open(os.path.join(decoy, "meta.json"), "w") as f:
                json.dump({"name": "decoy", "block": "b-escape"}, f)
            with open(os.path.join(decoy, "muster.json"), "w") as f:
                json.dump({"task": "uwb-escape"}, f)
            with open(os.path.join(decoy, "task.md"), "w") as f:
                f.write("# uwb-escape: Escaped runs directory\n")

        panes = [
            self.pane("b-escape", ".."),
            self.pane("b-escape", "../outside"),
            self.pane("b-escape", "."),
            self.pane("b-escape", ""),
            self.pane("b-escape", "sub/dir"),
            self.pane("b-escape", r"sub\dir"),
        ]
        out = self.run_lua({
            "mode": "picker_items",
            "panes": panes,
            "ls_entries": {self.runs: ["..", "../outside", ".", "sub/dir"]},
        })
        for item in out["result"]:
            self.assertEqual(item["subtitle"], "")
            self.assertNotIn("detail", item)

    def test_falls_back_to_meta_json_when_muster_json_absent_or_corrupt(self):
        self.write_run(
            "w-meta-only",
            meta={
                "name": "w-meta-only",
                "block": "b1",
                "muster": {"task": "uwb-9"},
                "task": "# uwb-9: Title from meta brief\n\nDetails.\n",
            },
        )
        self.write_run(
            "w-corrupt-muster",
            meta={"name": "w-corrupt-muster", "block": "b2", "muster": {"task": "uwb-10"}},
            raw_muster="{not valid json",
            task_md="# uwb-10: Recovered from task.md\n",
        )
        out = self.run_lua({
            "mode": "picker_items",
            "panes": [
                self.pane("b1", "w-meta-only"),
                self.pane("b2", "w-corrupt-muster"),
            ],
        })
        items = out["result"]
        self.assertEqual(items[0]["subtitle"], "uwb-9 · Title from meta brief")
        self.assertEqual(items[0]["detail"], "uwb-9")
        self.assertEqual(items[1]["subtitle"], "uwb-10 · Recovered from task.md")
        self.assertEqual(items[1]["detail"], "uwb-10")
        self.assertEqual(out["exec_calls"], [])

    def test_falls_back_to_claim_title_when_brief_has_no_heading(self):
        self.write_run(
            "w-claim-title",
            meta={"name": "w-claim-title", "block": "b1"},
            muster={"task": "uwb-60", "title": "Title stored in muster.json"},
        )
        out = self.run_lua({
            "mode": "picker_items",
            "panes": [self.pane("b1", "w-claim-title")],
        })
        item = out["result"][0]
        self.assertEqual(item["subtitle"], "uwb-60 · Title stored in muster.json")
        self.assertEqual(item["detail"], "uwb-60")
        self.assertEqual(out["exec_calls"], [])

    def test_ended_claims_show_status_in_detail(self):
        # meta.json keeps the original spawn-time muster dict (no `ended`), while
        # muster.json records `ended`, matching real rex-agent behavior.
        self.write_run(
            "w-closed",
            meta={"name": "w-closed", "block": "b1", "muster": {"task": "uwb-1"}},
            muster={"task": "uwb-1", "ended": {"how": "closed", "status": "closed"}},
            task_md="# uwb-1: Finished task\n",
        )
        self.write_run(
            "w-released",
            meta={"name": "w-released", "block": "b2", "muster": {"task": "uwb-2"}},
            muster={"task": "uwb-2", "ended": {"how": "released"}},
            task_md="# uwb-2: Released task\n",
        )
        self.write_run(
            "w-blocked",
            meta={"name": "w-blocked", "block": "b3", "muster": {"task": "uwb-3"}},
            muster={"task": "uwb-3", "ended": {"how": "blocked", "status": "blocked"}},
            task_md="# uwb-3: Blocked task\n",
        )
        out = self.run_lua({
            "mode": "picker_items",
            "panes": [
                self.pane("b1", "w-closed", state="done"),
                self.pane("b2", "w-released", state="idle"),
                self.pane("b3", "w-blocked", state="blocked"),
            ],
        })
        items = out["result"]
        self.assertEqual(items[0]["subtitle"], "uwb-1 · Finished task")
        self.assertEqual(items[0]["detail"], "uwb-1 · closed")
        self.assertEqual(items[1]["subtitle"], "uwb-2 · Released task")
        self.assertEqual(items[1]["detail"], "uwb-2 · open")
        self.assertEqual(items[2]["subtitle"], "uwb-3 · Blocked task")
        self.assertEqual(items[2]["detail"], "uwb-3 · blocked")
        self.assertEqual(out["exec_calls"], [])

    def test_closed_and_released_runs_without_local_title_do_not_call_muster(self):
        self.write_run(
            "w-closed-notitle",
            meta={"name": "w-closed-notitle", "block": "b1"},
            muster={"task": "uwb-50", "ended": {"how": "closed", "status": "closed"}},
        )
        self.write_run(
            "w-released-notitle",
            meta={"name": "w-released-notitle", "block": "b2"},
            muster={"task": "uwb-51", "ended": {"how": "released"}},
        )
        out = self.run_lua({
            "mode": "picker_items",
            "panes": [
                self.pane("b1", "w-closed-notitle", state="done"),
                self.pane("b2", "w-released-notitle", state="idle"),
            ],
        })
        items = out["result"]
        self.assertEqual(items[0]["subtitle"], "uwb-50")
        self.assertEqual(items[0]["detail"], "uwb-50 · closed")
        self.assertEqual(items[1]["subtitle"], "uwb-51")
        self.assertEqual(items[1]["detail"], "uwb-51 · open")
        self.assertEqual(out["exec_calls"], [])

    def test_blocked_run_without_local_title_requests_blocked_status_from_muster(self):
        self.write_run(
            "w-blocked-notitle",
            meta={"name": "w-blocked-notitle", "block": "b1"},
            muster={"task": "uwb-40", "ended": {"how": "blocked", "status": "blocked"}},
        )
        muster_payload = json.dumps({
            "tasks": [
                {"id": "uwb-40", "title": "Waiting on human decision"},
            ]
        })
        out = self.run_lua({
            "mode": "picker_items",
            "panes": [self.pane("b1", "w-blocked-notitle", state="blocked")],
            "muster_exec": {"ok": True, "code": 0, "stdout": muster_payload, "stderr": ""},
        })
        item = out["result"][0]
        self.assertEqual(item["subtitle"], "uwb-40 · Waiting on human decision")
        self.assertEqual(item["detail"], "uwb-40 · blocked")
        self.assertEqual(len(out["exec_calls"]), 1)
        self.assertEqual(
            out["exec_calls"][0]["argv"],
            ["/fake/bin/muster", "--json", "list", "--status", "in_progress", "--status", "blocked"],
        )

    def test_single_batched_muster_call_when_local_titles_are_missing(self):
        self.write_run(
            "w1",
            meta={"name": "w1", "block": "b1"},
            muster={"task": "uwb-1"},
        )
        self.write_run(
            "w2",
            meta={"name": "w2", "block": "b2", "task": "Plain brief with no heading"},
            muster={"task": "uwb-2"},
        )
        # Heading for a different task id must not be accepted as w3's title.
        self.write_run(
            "w3",
            meta={"name": "w3", "block": "b3"},
            muster={"task": "uwb-550"},
            task_md="# uwb-999: Wrong task heading\n",
        )
        # More than 500 tasks in the response: omitting `--limit` lets `muster list`
        # follow cursors across pages so tasks past 500 still resolve.
        tasks = [{"id": f"uwb-{i}", "title": f"Task {i}"} for i in range(1, 550)]
        tasks[0] = {"id": "uwb-1", "title": "First from muster"}
        tasks[1] = {"id": "uwb-2", "title": "Second from muster"}
        tasks.append({"id": "uwb-550", "title": "Third\nfrom muster"})
        muster_payload = json.dumps({"tasks": tasks})
        out = self.run_lua({
            "mode": "picker_items",
            "panes": [
                self.pane("b1", "w1"),
                self.pane("b2", "w2"),
                self.pane("b3", "w3"),
            ],
            "muster_exec": {"ok": True, "code": 0, "stdout": muster_payload, "stderr": ""},
        })
        items = out["result"]
        self.assertEqual(items[0]["subtitle"], "uwb-1 · First from muster")
        self.assertEqual(items[1]["subtitle"], "uwb-2 · Second from muster")
        self.assertEqual(items[2]["subtitle"], "uwb-550 · Third from muster")
        # Exactly ONE muster --json list call (no --limit so muster follows cursors).
        self.assertEqual(len(out["exec_calls"]), 1)
        call = out["exec_calls"][0]
        self.assertEqual(
            call["argv"],
            ["/fake/bin/muster", "--json", "list", "--status", "in_progress"],
        )
        self.assertEqual(call["opts"]["cwd"], "/")
        self.assertLessEqual(call["opts"]["timeout"], 10)
        for key in ("MUSTER_AGENT", "MUSTER_TASK", "MUSTER_TOKEN", "MUSTER_PROJECT"):
            self.assertIs(call["opts"]["env"][key], False)

    def test_strips_control_characters_escape_sequences_and_bidi_from_task_md_and_muster(self):
        # C0 (ESC, BEL, BS, TAB), DEL (0x7f), UTF-8 C1 (U+0085, U+009B),
        # bidi overrides/isolates/marks (U+202E, U+2066, U+2069, U+200E, U+061C),
        # and line separator (U+2028), alongside legitimate UTF-8.
        evil_local = (
            "\x1b[31mred\x1b[0m \x1b]0;pwned\x07 "
            "a\x00\x08b\x7fc \u0085nel\u009b2J "
            "\u202ereversed\u2066iso\u2069 \u200elrm\u061calm\u2028café — ok"
        )
        evil_remote = "\x1b[31mremote\x00\x1b]0;title\x07\x7f\u009b31m\u202eevil café"
        self.write_run(
            "w-local",
            meta={"name": "w-local", "block": "b1"},
            muster={"task": "uwb-70"},
            task_md=f"# uwb-70: {evil_local}\n",
        )
        self.write_run(
            "w-remote",
            meta={"name": "w-remote", "block": "b2"},
            muster={"task": "uwb-71"},
        )
        muster_payload = json.dumps({"tasks": [{"id": "uwb-71", "title": evil_remote}]})
        sessions = [{"session_id": "s1", "label": "agents"}]
        views = {
            "s1": {
                "label": "agents",
                "windows": [
                    {
                        "window_id": "w1",
                        "label": "w-local",
                        "layers": [{"blocks": [{"block_id": "b1", "creator_name": "com.superlogical.terminal"}]}],
                    },
                    {
                        "window_id": "w2",
                        "label": "w-remote",
                        "layers": [{"blocks": [{"block_id": "b2", "creator_name": "com.superlogical.terminal"}]}],
                    },
                ],
            }
        }
        program_status = {
            "b1": {"records": [{"id": "", "app": "claude-code", "state": "working", "msg": ""}]},
            "b2": {"records": [{"id": "", "app": "claude-code", "state": "working", "msg": ""}]},
        }
        out_go = self.run_lua({
            "mode": "action",
            "action_name": "agents_go",
            "sessions": sessions,
            "views": views,
            "program_status": program_status,
            "muster_exec": {"ok": True, "code": 0, "stdout": muster_payload, "stderr": ""},
            "pick_return": None,
        })
        out_list = self.run_lua({
            "mode": "action",
            "action_name": "agents_list",
            "sessions": sessions,
            "views": views,
            "program_status": program_status,
            "muster_exec": {"ok": True, "code": 0, "stdout": muster_payload, "stderr": ""},
        })

        bidi_and_sep = {
            "\u061c", "\u200e", "\u200f", "\u2028", "\u2029",
            "\u202a", "\u202b", "\u202c", "\u202d", "\u202e",
            "\u2066", "\u2067", "\u2068", "\u2069",
        }
        items = out_go["pick_calls"][0]["items"]
        texts = [items[0]["subtitle"], items[1]["subtitle"]] + out_list["result"].splitlines()
        for text in texts:
            for ch in text:
                cp = ord(ch)
                self.assertFalse(
                    cp < 0x20 or cp == 0x7F or (0x80 <= cp <= 0x9F),
                    f"control char U+{cp:04X} leaked in {text!r}",
                )
                self.assertNotIn(ch, bidi_and_sep, f"bidi/sep char U+{cp:04X} leaked in {text!r}")

        # Legitimate UTF-8 survives intact.
        self.assertIn("café — ok", items[0]["subtitle"])
        self.assertIn("café", items[1]["subtitle"])
        self.assertIn("reversediso", items[0]["subtitle"])

    def test_caps_overlong_title_from_task_md_and_muster_without_splitting_utf8(self):
        self.write_run(
            "w-huge",
            meta={"name": "w-huge", "block": "b1"},
            muster={"task": "uwb-80"},
            task_md="# uwb-80: " + ("a" * 200_000) + "\n",
        )
        self.write_run(
            "w-utf8-over",
            meta={"name": "w-utf8-over", "block": "b2"},
            muster={"task": "uwb-81"},
            task_md="# uwb-81: " + ("é" * 250) + "\n",
        )
        self.write_run(
            "w-utf8-exact",
            meta={"name": "w-utf8-exact", "block": "b3"},
            muster={"task": "uwb-82"},
            task_md="# uwb-82: " + ("é" * 200) + "\n",
        )
        self.write_run(
            "w-muster-over",
            meta={"name": "w-muster-over", "block": "b4"},
            muster={"task": "uwb-83"},
        )
        muster_payload = json.dumps({"tasks": [{"id": "uwb-83", "title": "x" * 500}]})
        out = self.run_lua({
            "mode": "picker_items",
            "panes": [
                self.pane("b1", "w-huge"),
                self.pane("b2", "w-utf8-over"),
                self.pane("b3", "w-utf8-exact"),
                self.pane("b4", "w-muster-over"),
            ],
            "muster_exec": {"ok": True, "code": 0, "stdout": muster_payload, "stderr": ""},
        })
        items = out["result"]
        t_huge = items[0]["subtitle"].split(" · ", 1)[1]
        self.assertEqual(len(t_huge), 200)
        self.assertTrue(t_huge.endswith("…"))

        t_utf8_over = items[1]["subtitle"].split(" · ", 1)[1]
        self.assertEqual(t_utf8_over, ("é" * 199) + "…")

        t_utf8_exact = items[2]["subtitle"].split(" · ", 1)[1]
        self.assertEqual(t_utf8_exact, "é" * 200)

        t_muster_over = items[3]["subtitle"].split(" · ", 1)[1]
        self.assertEqual(len(t_muster_over), 200)
        self.assertTrue(t_muster_over.endswith("…"))

    def test_fails_soft_when_muster_missing_unreachable_timed_out_or_malformed(self):
        self.write_run("w1", meta={"name": "w1", "block": "b1"}, muster={"task": "uwb-17"})
        cases = [
            {"missing": True, "err": "no such file or directory"},
            {"ok": False, "code": 6, "stdout": "", "stderr": "connection refused"},
            {"ok": False, "timed_out": True, "stdout": "", "stderr": ""},
            {"ok": True, "code": 0, "stdout": "{bad json", "stderr": ""},
        ]
        for muster_exec in cases:
            with self.subTest(muster_exec=muster_exec):
                out = self.run_lua({
                    "mode": "picker_items",
                    "panes": [self.pane("b1", "w1", msg="compiling")],
                    "muster_exec": muster_exec,
                })
                item = out["result"][0]
                self.assertEqual(item["id"], "1")
                self.assertEqual(item["subtitle"], "uwb-17  — compiling")
                self.assertEqual(item["detail"], "uwb-17")

    def test_worker_without_task_and_missing_runs_dir_fail_soft(self):
        self.write_run(
            "w-plain",
            meta={"name": "w-plain", "block": "b1", "task": "Investigate flaky test"},
            task_md="Investigate flaky test\n",
        )
        out = self.run_lua({
            "mode": "picker_items",
            "panes": [self.pane("b1", "w-plain", msg="reading logs")],
        })
        item = out["result"][0]
        self.assertEqual(item["subtitle"], "reading logs")
        self.assertNotIn("detail", item)
        self.assertEqual(out["exec_calls"], [])

        # Missing rex_agent_home / runs directory fails soft without raising.
        out2 = self.run_lua({
            "mode": "picker_items",
            "rex_agent_home": os.path.join(self.tmp.name, "does-not-exist"),
            "ls_entries": {},
            "panes": [self.pane("b1", "w-plain", msg="reading logs")],
        })
        self.assertEqual(out2["result"][0]["subtitle"], "reading logs")
        self.assertNotIn("detail", out2["result"][0])

    def test_remote_pane_is_not_matched_against_local_run_folder(self):
        self.write_run(
            "m-picker-title",
            meta={"name": "m-picker-title", "block": "b1"},
            muster={"task": "muster-28"},
            task_md="# muster-28: Local task\n",
        )
        out = self.run_lua({
            "mode": "picker_items",
            "panes": [self.pane("b1", "m-picker-title", server="debian", msg="remote")],
        })
        self.assertEqual(out["result"][0]["subtitle"], "remote")
        self.assertNotIn("detail", out["result"][0])
        self.assertEqual(out["exec_calls"], [])

    def test_special_characters_in_id_and_title(self):
        self.write_run(
            "w-special",
            meta={"name": "w-special", "block": "b1"},
            muster={"task": "my-proj-42"},
            task_md="# my-proj-42: Keep 100% of (a+b) [c-d] — $foo?\r\nBody\r\n",
        )
        out = self.run_lua({
            "mode": "picker_items",
            "panes": [self.pane("b1", "w-special")],
        })
        self.assertEqual(
            out["result"][0]["subtitle"],
            "my-proj-42 · Keep 100% of (a+b) [c-d] — $foo?",
        )
        self.assertEqual(out["result"][0]["detail"], "my-proj-42")

    def test_agents_go_and_agents_list_end_to_end_order_keys_and_selection(self):
        self.write_run(
            "w-blocked",
            meta={"name": "w-blocked", "block": "b-blk"},
            muster={"task": "muster-10", "token": "secret-1"},
            task_md="# muster-10: Urgent fix\n",
        )
        self.write_run(
            "w-done",
            meta={"name": "w-done", "block": "b-done"},
            muster={"task": "muster-11", "ended": {"how": "closed", "status": "closed"}},
            task_md="# muster-11: Completed task\n",
        )
        sessions = [{"session_id": "s1", "label": "agents"}]
        views = {
            "s1": {
                "label": "agents",
                "windows": [
                    {
                        "window_id": "w1",
                        "label": "w-working",
                        "layers": [{"blocks": [{"block_id": "b-wrk", "creator_name": "com.superlogical.terminal"}]}],
                    },
                    {
                        "window_id": "w2",
                        "label": "w-blocked",
                        "layers": [{"blocks": [{"block_id": "b-blk", "creator_name": "com.superlogical.terminal"}]}],
                    },
                    {
                        "window_id": "w3",
                        "label": "w-done",
                        "layers": [{"blocks": [{"block_id": "b-done", "creator_name": "com.superlogical.terminal"}]}],
                    },
                ],
            }
        }
        program_status = {
            "b-wrk": {"records": [{"id": "", "app": "codex", "state": "working", "msg": "building"}]},
            "b-blk": {"records": [{"id": "", "app": "claude-code", "state": "blocked", "msg": "permission"}]},
            "b-done": {"records": [{"id": "", "app": "antigravity", "state": "done", "msg": ""}]},
        }

        # 1. agents_go: needing-you first (blocked, then done, then working), pick "2" (w-done).
        out = self.run_lua({
            "mode": "action",
            "action_name": "agents_go",
            "sessions": sessions,
            "views": views,
            "program_status": program_status,
            "pick_return": "2",
        })
        self.assertTrue(out["has_resume_rule"])
        self.assertEqual(len(out["pick_calls"]), 1)
        items = out["pick_calls"][0]["items"]
        self.assertEqual([it["id"] for it in items], ["1", "2", "3"])
        self.assertEqual(items[0]["title"], "⚠︎ needs you · Claude · agents › w-blocked")
        self.assertEqual(items[0]["subtitle"], "muster-10 · Urgent fix  — permission")
        self.assertEqual(items[0]["detail"], "muster-10")
        self.assertEqual(items[1]["title"], "✓ done · Antigravity · agents › w-done")
        self.assertEqual(items[1]["subtitle"], "muster-11 · Completed task")
        self.assertEqual(items[1]["detail"], "muster-11 · closed")
        self.assertEqual(items[2]["title"], "… working · Codex · agents › w-working")
        self.assertEqual(items[2]["subtitle"], "building")
        self.assertNotIn("detail", items[2])
        # Selected item "2" focuses b-done / w3.
        self.assertIn(
            {"method": "session.focus_block", "args": {"session_id": "s1", "block_id": "b-done"}},
            out["api_calls"],
        )
        self.assertEqual(
            out["client_calls"],
            [{"method": "session.select", "args": {"session_id": "s1", "window_id": "w3"}}],
        )

        # 2. agents_list: same order, task titles included, ended claim tagged [closed].
        out_list = self.run_lua({
            "mode": "action",
            "action_name": "agents_list",
            "sessions": sessions,
            "views": views,
            "program_status": program_status,
        })
        self.assertEqual(
            out_list["result"].splitlines(),
            [
                "⚠︎ needs you · Claude · agents › w-blocked  — muster-10 · Urgent fix  — permission",
                "✓ done · Antigravity · agents › w-done  — muster-11 · Completed task [closed]",
                "… working · Codex · agents › w-working  — building",
            ],
        )

    def test_agents_go_caps_picker_at_2000_items_keeping_highest_priority_first(self):
        self.write_run(
            "w-need",
            meta={"name": "w-need", "block": "b-need"},
            muster={"task": "muster-99"},
            task_md="# muster-99: Blocked worker must stay at the top\n",
        )
        windows = []
        program_status = {}
        # Put 2,025 lower-priority working panes first, and the needing-you panes at the end
        # so the cap must keep the sorted front (not the tail).
        for i in range(2025):
            bid = f"b-{i:04d}"
            windows.append({
                "window_id": f"w-{i:04d}",
                "label": f"tab-{i:04d}",
                "layers": [{"blocks": [{"block_id": bid, "creator_name": "com.superlogical.terminal"}]}],
            })
            program_status[bid] = {"records": [{"id": "", "app": "claude-code", "state": "working", "msg": ""}]}
        for bid, wid, label, state in (
            ("b-need", "w-need", "w-need", "blocked"),
            ("b-err", "w-err", "w-err", "error"),
            ("b-done", "w-done", "w-done", "done"),
        ):
            windows.append({
                "window_id": wid,
                "label": label,
                "layers": [{"blocks": [{"block_id": bid, "creator_name": "com.superlogical.terminal"}]}],
            })
            program_status[bid] = {"records": [{"id": "", "app": "claude-code", "state": state, "msg": ""}]}

        out = self.run_lua({
            "mode": "action",
            "action_name": "agents_go",
            "sessions": [{"session_id": "s1", "label": "agents"}],
            "views": {"s1": {"label": "agents", "windows": windows}},
            "program_status": program_status,
            "pick_return": "1",
        })
        items = out["pick_calls"][0]["items"]
        self.assertEqual(len(items), 2000)
        self.assertEqual(items[0]["id"], "1")
        self.assertEqual(items[0]["title"], "⚠︎ needs you · Claude · agents › w-need")
        self.assertEqual(items[0]["subtitle"], "muster-99 · Blocked worker must stay at the top")
        self.assertEqual(items[1]["title"], "✕ error · Claude · agents › w-err")
        self.assertEqual(items[2]["title"], "✓ done · Claude · agents › w-done")
        self.assertEqual(items[3]["title"], "… working · Claude · agents › tab-0000")
        self.assertEqual(items[-1]["id"], "2000")
        self.assertEqual(items[-1]["title"], "… working · Claude · agents › tab-1996")
        # Selecting "1" focuses the kept blocked pane.
        self.assertIn(
            {"method": "session.focus_block", "args": {"session_id": "s1", "block_id": "b-need"}},
            out["api_calls"],
        )

    # ------------------------------------------------------------ Debian's agents (#653)

    def mac_server(self):
        """One local session with a working pane and a blocked one, as `rex.call` gives it."""
        def window(wid, label, bid):
            block = {"block_id": bid, "creator_name": "com.superlogical.terminal"}
            return {"window_id": wid, "label": label, "layers": [{"blocks": [block]}]}

        return {
            "sessions": [{"session_id": "s1", "label": "agents"}],
            "views": {"s1": {"label": "agents", "windows": [
                window("w1", "m-working", "b1"), window("w2", "m-blocked", "b2"),
            ]}},
            "program_status": {
                "b1": {"records": [{"id": "", "app": "codex", "state": "working", "msg": "building"}]},
                "b2": {"records": [{"id": "", "app": "claude-code", "state": "blocked", "msg": "permission"}]},
            },
        }

    MAC_LINES = [
        "⚠︎ needs you · Claude · agents › m-blocked  — permission",
        "… working · Codex · agents › m-working  — building",
    ]

    def debian_pane(self, block_id, window, state="working", app="Claude", msg="", session="agents"):
        return {"session_id": "d-" + session, "session": session, "window_id": "dw-" + window,
                "window": window, "block_id": block_id, "app": app, "state": state, "msg": msg}

    def ok(self, value):
        return {"ok": True, "code": 0, "stdout": json.dumps(value), "stderr": ""}

    def debian_up(self, **extra):
        panes = [
            self.debian_pane("d1", "m-there", state="blocked", msg="approve"),
            self.debian_pane("d2", "m-done", state="done", app="Antigravity"),
            self.debian_pane("d3", "shell", state="idle"),
        ]
        secret = "tok_debian_secret_123"
        status = [
            {"name": "m-there", "block": "d1", "state": "blocked", "task": "uwb-5 in_progress", "token": secret},
            {"name": "m-done", "block": "d2", "state": "done", "task": "uwb-6 closed"},
            {"name": "shell", "block": "d3", "state": "idle", "task": None},
        ]
        scenario = dict(
            self.mac_server(),
            debian="debian",
            rex_exec={"debian do": self.ok(panes), "debian api": self.ok({})},
            status_exec=self.ok(status),
            muster_exec=self.ok({"tasks": [{"id": "uwb-5", "title": "Fix it on Debian"}]}),
        )
        scenario.update(extra)
        return scenario

    def go(self, scenario, **extra):
        return self.run_lua(dict(scenario, mode="action", action_name="agents_go", **extra))

    def programs(self, out):
        names = [c["argv"][0].rsplit("/", 1)[-1] for c in out["exec_calls"]]
        return [n for n in names if n != "ls"]  # the Mac's own run-folder scan

    def test_debian_agents_follow_the_macs_with_task_titles(self):
        out = self.go(self.debian_up())
        items = out["pick_calls"][0]["items"]
        self.assertEqual([i["id"] for i in items], ["1", "2", "3", "4", "5"])
        self.assertEqual(
            [i["title"] for i in items],
            [
                "⚠︎ needs you · Claude · agents › m-blocked",
                "… working · Codex · agents › m-working",
                "⚠︎ needs you · Claude · Debian › agents › m-there",
                "✓ done · Antigravity · Debian › agents › m-done",
                "· idle · Claude · Debian › agents › shell",
            ],
        )
        self.assertEqual([i.get("icon") for i in items], [None, None, "server", "server", "server"])
        self.assertEqual(items[2]["subtitle"], "uwb-5 · Fix it on Debian  — approve")
        self.assertEqual(items[2]["detail"], "uwb-5")
        # A closed task isn't in the open list: its id and status still show.
        self.assertEqual((items[3]["subtitle"], items[3]["detail"]), ("uwb-6", "uwb-6 · closed"))
        self.assertNotIn("detail", items[4])
        self.assertNotIn("tok_debian_secret_123", json.dumps(out))

        # One `rex do` on Debian, one rex-agent call there, one muster call: each time-boxed.
        self.assertEqual(self.programs(out), ["rex", "rex-agent", "muster"])
        read, status, _ = [c for c in out["exec_calls"] if c["argv"][0] != "/bin/ls"]
        self.assertEqual(read["argv"][1:5], ["-S", "debian", "do", "-e"])
        self.assertEqual(
            read["argv"][5], f"return loadfile({json.dumps(AGENTS_LUA)})('agents').agent_panes()"
        )
        # --no-check: pane checks there would take 2 s for each worker whose pane is gone.
        self.assertEqual(status["argv"][1:], ["--host", "debian", "status", "--json", "--no-check"])
        self.assertLessEqual(read["opts"]["timeout"] + status["opts"]["timeout"], 10)

        listed = self.run_lua(self.debian_up(mode="action", action_name="agents_list"))
        self.assertEqual(
            listed["result"].splitlines(),
            self.MAC_LINES + [
                "⚠︎ needs you · Claude · Debian › agents › m-there  — uwb-5 · Fix it on Debian  — approve",
                "✓ done · Antigravity · Debian › agents › m-done  — uwb-6 [closed]",
                "· idle · Claude · Debian › agents › shell",
            ],
        )

    def test_the_script_sent_to_debian_returns_its_panes(self):
        calls = self.go(self.debian_up())["exec_calls"]
        sent = next(c["argv"][5] for c in calls if c["argv"][1] == "-S")
        out = self.run_lua(dict(self.mac_server(), mode="run_code", code=sent))
        self.assertEqual([p["block_id"] for p in out["result"]], ["b2", "b1"])

    def test_picking_a_debian_agent_focuses_it_there_and_switches_the_app(self):
        out = self.go(self.debian_up(), pick_return="3")
        focus = out["exec_calls"][-1]["argv"]
        self.assertEqual(focus[1:6], ["-S", "debian", "api", "call", "session.focus_block"])
        self.assertEqual(json.loads(focus[6]), {"session_id": "d-agents", "block_id": "d1"})
        self.assertNotIn("session.focus_block", [c["method"] for c in out["api_calls"]])
        self.assertEqual(
            out["client_calls"],
            [{"method": "session.select", "args": {"session_id": "d-agents", "window_id": "dw-m-there"}}],
        )

    def test_a_debian_that_stops_answering_at_the_pick_leaves_the_app_where_it_is(self):
        scenario = self.debian_up()
        scenario["rex_exec"]["debian api"] = {"ok": False, "timed_out": True, "stdout": "", "stderr": ""}
        out = self.go(scenario, pick_return="3", expect_error=True)
        self.assertFalse(out["result"]["ok"])
        self.assertIn("couldn't focus the pane: no answer in", out["result"]["error"])
        self.assertEqual(out["client_calls"], [])

    def test_unreachable_or_slow_debian_leaves_the_macs_agents_and_one_note(self):
        cases = [
            ({"ok": False, "code": 1, "stdout": "",
              "stderr": "Error: connecting to Rex server: no such host\nprobing again\n"},
             "Error: connecting to Rex server: no such host"),
            ({"ok": False, "timed_out": True, "stdout": "", "stderr": ""}, "no answer in 5 s"),
            ({"ok": True, "code": 0, "stdout": "{bad", "stderr": ""}, "rex gave no list of panes"),
            # A JSON object is no list either, though it decodes to a table as a list does.
            ({"ok": True, "code": 0, "stdout": '{"a":1}\n', "stderr": ""},
             "rex gave no list of panes"),
        ]
        for answer, why in cases:
            with self.subTest(why=why):
                down = dict(self.mac_server(), debian="debian", rex_exec={"debian do": answer})
                out = self.go(down, pick_return="note-1")
                items = out["pick_calls"][0]["items"]
                self.assertEqual([i["id"] for i in items], ["1", "2", "note-1"])
                self.assertEqual(items[2], {"id": "note-1", "title": "Debian wasn't reached", "subtitle": why})
                # Debian isn't asked anything more, and picking the note goes nowhere.
                self.assertEqual(self.programs(out), ["rex"])
                self.assertEqual(out["client_calls"], [])
                listed = self.run_lua(dict(down, mode="action", action_name="agents_list"))
                self.assertEqual(
                    listed["result"].splitlines(),
                    self.MAC_LINES + ["Debian wasn't reached: " + why],
                )

    def test_an_answer_that_is_no_list_is_logged_and_an_empty_one_is_no_agents(self):
        def answer(text):
            scenario = self.debian_up()
            scenario["rex_exec"]["debian do"] = {"ok": True, "code": 0, "stdout": text, "stderr": ""}
            return self.go(scenario)

        out = answer('{"error":"no"}\n')
        self.assertEqual(out["log_calls"], [
            'agents: `rex do` on debian answered with no list of panes: {"error":"no"}',
        ])
        # Rex prints an empty Lua table as {}: a Debian with no agents is no failure.
        for text in ("{}\n", "[]\n"):
            with self.subTest(text=text):
                out = answer(text)
                self.assertEqual([i["id"] for i in out["pick_calls"][0]["items"]], ["1", "2"])
                self.assertEqual(out["log_calls"], [])

    def test_rows_and_the_note_use_the_configured_name(self):
        scenario = self.debian_up(debian="pc")
        scenario["rex_exec"] = {"pc do": scenario["rex_exec"]["debian do"]}
        out = self.go(scenario)
        self.assertEqual(out["pick_calls"][0]["items"][2]["title"],
                         "⚠︎ needs you · Claude · pc › agents › m-there")
        status = next(c for c in out["exec_calls"] if c["argv"][0] == "/fake/bin/rex-agent")
        self.assertEqual(status["argv"][1:3], ["--host", "pc"])

        scenario["rex_exec"] = {"pc do": {"ok": False, "timed_out": True}}
        items = self.go(scenario)["pick_calls"][0]["items"]
        self.assertEqual(items[-1]["title"], "pc wasn't reached")

    def test_a_long_error_from_rex_is_capped_at_200_characters(self):
        stderr = "Error: " + "é" * 400
        down = dict(self.mac_server(), debian="debian",
                    rex_exec={"debian do": {"ok": False, "code": 1, "stdout": "", "stderr": stderr}})
        why = self.go(down)["pick_calls"][0]["items"][-1]["subtitle"]
        self.assertEqual(why, stderr[:199] + "…")

    def test_debians_rows_without_their_string_ids_are_dropped(self):
        good = self.debian_pane("d1", "good")
        bad = []
        for key in ("session_id", "window_id", "block_id"):
            for value in (7, None):
                pane = self.debian_pane("d2", "bad")
                if value is None:
                    del pane[key]
                else:
                    pane[key] = value
                bad.append(pane)
        scenario = self.debian_up()
        scenario["rex_exec"]["debian do"] = self.ok(bad + ["junk", good])
        titles = [i["title"] for i in self.go(scenario)["pick_calls"][0]["items"]]
        self.assertEqual(titles[2:], ["… working · Claude · Debian › agents › good"])

    def test_no_agents_anywhere_but_an_unreached_debian_says_so(self):
        out = self.go({"debian": "debian", "rex_exec": {"debian do": {"ok": False, "timed_out": True}}})
        self.assertEqual(out["result"], "no agents; Debian wasn't reached: no answer in 5 s")
        self.assertEqual(out["pick_calls"], [])

    def test_debian_agents_show_without_tasks_when_rex_agent_fails(self):
        for answer in (
            {"ok": False, "timed_out": True, "stdout": "", "stderr": ""},
            {"ok": False, "code": 255, "stdout": "", "stderr": "ssh: connect refused"},
            {"ok": True, "code": 0, "stdout": "[bad", "stderr": ""},
        ):
            with self.subTest(answer=answer):
                out = self.go(self.debian_up(status_exec=answer))
                # A call that failed says why in Rex's log.
                self.assertEqual([m.startswith("agents: no task ids from debian: ")
                                  for m in out["log_calls"]], [] if answer["ok"] else [True])
                items = out["pick_calls"][0]["items"]
                self.assertEqual([i["id"] for i in items], ["1", "2", "3", "4", "5"])
                self.assertEqual(items[2]["subtitle"], "approve")
                self.assertNotIn("detail", items[2])

    def test_a_live_debian_workers_task_wins_over_an_exited_one_on_the_same_pane(self):
        status = [
            {"block": "d1", "state": "exited", "task": "uwb-1 open"},
            {"block": "d1", "state": "working", "task": "uwb-5 in_progress"},
            {"block": "d1", "state": "exited", "task": "uwb-2 open"},
        ]
        out = self.go(self.debian_up(status_exec=self.ok(status)))
        self.assertEqual(out["pick_calls"][0]["items"][2]["detail"], "uwb-5")

    def test_a_refused_status_logs_the_reason_not_the_usage_text(self):
        stderr = "usage: rex-agent [-h] {" + "spawn," * 60 + "}\nrex-agent: error: unrecognized arguments: --no-check\n"
        answer = {"ok": False, "code": 2, "stdout": "", "stderr": stderr}
        self.assertEqual(self.go(self.debian_up(status_exec=answer))["log_calls"], [
            "agents: no task ids from debian: rex-agent: error: unrecognized arguments: --no-check",
        ])

    def test_huge_error_output_logs_its_last_line_at_once(self):
        # A pattern for the last line takes minutes on a line this long (the harness gives 15 s).
        stderr = "x" * 300000 + "\nrex-agent: error: the last line\r\n \n\n"
        answer = {"ok": False, "code": 1, "stdout": "", "stderr": stderr}
        self.assertEqual(self.go(self.debian_up(status_exec=answer))["log_calls"], [
            "agents: no task ids from debian: rex-agent: error: the last line",
        ])

    def test_debians_text_loses_its_control_characters(self):
        pane = self.debian_pane("d1", "w\x1b[31m", msg="a\x07b\u202ec", session="s\nt",
                                app="Cl\u202eaude\x07")
        scenario = self.debian_up()
        scenario["rex_exec"]["debian do"] = self.ok([pane])
        item = self.go(scenario)["pick_calls"][0]["items"][2]
        self.assertEqual(item["title"], "… working · Claude · Debian › s t › w [31m")
        self.assertTrue(item["subtitle"].endswith("— a bc"), item["subtitle"])

    def test_run_from_a_debian_session_still_reads_and_focuses_the_mac(self):
        # rex.call goes to Debian then: the Mac's panes come from the Mac's own `rex`.
        mine = [dict(self.debian_pane("b9", "mac-tab"), session_id="m-s", window_id="m-w")]
        scenario = self.debian_up(ctx={"server": "debian"}, pick_return="1")
        scenario["rex_exec"]["local do"] = self.ok(mine)
        scenario["rex_exec"]["local api"] = self.ok({})
        out = self.go(scenario)
        titles = [i["title"] for i in out["pick_calls"][0]["items"]]
        self.assertEqual(titles[0], "… working · Claude · agents › mac-tab")
        self.assertEqual(len(titles), 4)
        self.assertEqual(out["api_calls"], [])
        # The Mac's read is time-boxed too: with Debian's two calls it fits an action's 30 s.
        local = next(c for c in out["exec_calls"] if c["argv"][1:2] == ["do"])
        self.assertLessEqual(local["opts"]["timeout"], 5)
        focus = out["exec_calls"][-1]["argv"]
        self.assertEqual(focus[1:4], ["api", "call", "session.focus_block"])
        self.assertEqual(json.loads(focus[4]), {"session_id": "m-s", "block_id": "b9"})
        self.assertEqual(out["client_calls"][0]["args"], {"session_id": "m-s", "window_id": "m-w"})

        del scenario["rex_exec"]["local do"]
        items = self.go(scenario, pick_return="note-1")["pick_calls"][0]["items"]
        self.assertEqual(items[-1]["title"], "The Mac's agents weren't read")

    def test_the_2000_item_cap_holds_with_debians_agents_and_a_note(self):
        many = [self.debian_pane(f"d{i:04d}", f"t{i:04d}") for i in range(2005)]
        scenario = self.debian_up(status_exec=self.ok([]))
        scenario["rex_exec"]["debian do"] = self.ok(many)
        items = self.go(scenario)["pick_calls"][0]["items"]
        self.assertEqual(len(items), 2000)
        self.assertEqual(items[0]["title"], "⚠︎ needs you · Claude · agents › m-blocked")
        self.assertEqual(items[-1]["title"], "… working · Claude · Debian › agents › t1997")

        # A note takes one of the 2,000 rows.
        view = {"label": "agents", "windows": [
            {"window_id": f"w{i}", "label": f"t{i}", "layers": [{"blocks": [
                {"block_id": f"b{i}", "creator_name": "com.superlogical.terminal"}]}]}
            for i in range(2001)
        ]}
        out = self.go({
            "debian": "debian",
            "rex_exec": {"debian do": {"ok": False, "timed_out": True}},
            "sessions": [{"session_id": "s1"}],
            "views": {"s1": view},
            "program_status": {
                f"b{i}": {"records": [{"id": "", "app": "codex", "state": "idle"}]} for i in range(2001)
            },
        })
        items = out["pick_calls"][0]["items"]
        self.assertEqual((len(items), items[-1]["id"]), (2000, "note-1"))

    def test_script_mode_returns_nothing(self):
        out = self.run_lua({"mode": "script_return"})
        self.assertTrue(out["returned_nil"])


class RexConfigCheckTest(unittest.TestCase):
    rex_bin = None

    @classmethod
    def setUpClass(cls):
        cls.rex_bin = find_rex()
        if not cls.rex_bin:
            msg = "rex binary not installed on this machine"
            if ci_or_required():
                raise AssertionError(f"{msg} (CI=true / MUSTER_REQUIRE_LUA=1 forbids skipping)")
            raise unittest.SkipTest(msg)

    def test_rex_config_check_loads_agents_lua_standalone_and_with_muster_lua(self):
        with tempfile.TemporaryDirectory() as tmp:
            shutil.copy2(AGENTS_LUA, os.path.join(tmp, "agents.lua"))
            shutil.copy2(MUSTER_LUA, os.path.join(tmp, "muster.lua"))

            for name, body in (
                (
                    "standalone.lua",
                    'local agents = require("agents")\n'
                    'rex.bind("ctrl+cmd+a", "agents_go")\n'
                    'rex.bind("ctrl+cmd+j", "agents_next")\n'
                    'rex.bind("ctrl+cmd+n", "agents_spawn")\n',
                ),
                (
                    "with_muster.lua",
                    'local muster = require("muster")\n'
                    'local agents = require("agents")\n'
                    'rex.bind("ctrl+cmd+a", "agents_go")\n',
                ),
            ):
                with self.subTest(config=name):
                    cfg = os.path.join(tmp, name)
                    with open(cfg, "w") as f:
                        f.write(body)
                    p = subprocess.run(
                        [self.rex_bin, "config", "check", cfg],
                        capture_output=True,
                        text=True,
                        timeout=15,
                    )
                    self.assertEqual(
                        p.returncode,
                        0,
                        f"rex config check failed:\nstdout: {p.stdout}\nstderr: {p.stderr}",
                    )
                    self.assertIn("rex-agent (agents.lua:", p.stdout)
                    self.assertNotIn("already defined", p.stdout)
                    self.assertNotIn("warning ", p.stdout)

    def test_rex_embedded_lua_runs_picker_harness(self):
        # Exercise the exact `rex config check` runner path used on CI Linux runners.
        with tempfile.TemporaryDirectory() as tmp:
            home = os.path.join(tmp, "rex-agent-home")
            run_dir = os.path.join(home, "runs", "m-picker-title")
            os.makedirs(run_dir)
            with open(os.path.join(run_dir, "meta.json"), "w") as f:
                json.dump({"name": "m-picker-title", "block": "b1"}, f)
            with open(os.path.join(run_dir, "muster.json"), "w") as f:
                json.dump({"task": "muster-28", "token": "secret"}, f)
            with open(os.path.join(run_dir, "task.md"), "w") as f:
                f.write("# muster-28: Embedded Rex Lua check\n")

            harness = os.path.join(tmp, "harness.lua")
            with open(harness, "w") as f:
                f.write(LUA_HARNESS)
            spath = os.path.join(tmp, "scenario.json")
            with open(spath, "w") as f:
                json.dump(
                    {
                        "mode": "picker_items",
                        "rex_agent_home": home,
                        "muster_bin": "/fake/bin/muster",
                        "panes": [
                            {
                                "session_id": "s1",
                                "session": "agents",
                                "window_id": "w1",
                                "window": "m-picker-title",
                                "block_id": "b1",
                                "app": "Antigravity",
                                "state": "working",
                                "msg": "",
                            }
                        ],
                    },
                    f,
                )
            out = execute_harness(("rex", self.rex_bin), tmp, harness, spath)
            self.assertEqual(
                out["result"][0]["subtitle"],
                "muster-28 · Embedded Rex Lua check",
            )
            self.assertEqual(out["result"][0]["detail"], "muster-28")
            self.assertEqual(out["exec_calls"], [])


if __name__ == "__main__":
    unittest.main()
