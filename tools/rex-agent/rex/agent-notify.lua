-- agent-notify.lua: a macOS notification when an agent in any Rex pane needs you.
--
-- Claude Code and Codex report their state to Rex (the Program Status Protocol, OSC 7501).
-- This script listens to every session and notifies when an agent becomes blocked (a
-- permission, a question, a sign-in), errors, or finishes a turn.
--
-- Rex for Mac's own Program Activity notifications are the main source
-- (Settings > Notifications > Program Activity): they cover every event while Rex is in the
-- background. This script now fills only the gap Rex leaves: it notifies only while Rex is the
-- frontmost app (an agent in a tab or session you aren't looking at). Run with front_only=false
-- to notify always, as before.
--
-- Run:   rex do ~/.config/rex/agent-notify.lua --all            (done=false: skip "finished")
-- Kept running by a launch agent: tools/rex-agent/install.sh --notify writes
-- ~/Library/LaunchAgents/local.rex-agent-notify.plist from rex-agent-notify.plist.in.
-- Log: ~/Library/Logs/rex-agent-notify.log

local AGENTS = { ["claude-code"] = "Claude", codex = "Codex", antigravity = "Antigravity" }
local notify_done = not (rex.args.done == false or rex.args.done == "false")
local front_only = not (rex.args.front_only == false or rex.args.front_only == "false")
local REX_BUNDLE = "com.superlogical.rex"

-- Is Rex for Mac the frontmost app? lsappinfo needs no Automation permission.
local function rex_in_front()
  local r = rex.exec({ "/bin/sh", "-c", "/usr/bin/lsappinfo info -only bundleid \"$(/usr/bin/lsappinfo front)\"" }, { timeout = 5 })
  if not r or not r.ok then return true end    -- unsure: notify rather than miss it
  return (r.stdout or ""):find(REX_BUNDLE, 1, true) ~= nil
end
local last = {}      -- block_id -> last root state seen
local sent = {}      -- block_id .. state -> os.time() of the last notification

local function where(session_id, block_id)
  local v = rex.call("session.view", { session_id = session_id })
  if not v then return "Rex" end
  for _, w in ipairs(v.windows or {}) do
    for _, l in ipairs(w.layers or {}) do
      for _, b in ipairs(l.blocks or {}) do
        if b.block_id == block_id then
          return (v.label or "session") .. " › " .. (w.label or "tab")
        end
      end
    end
  end
  return v.label or "Rex"
end

local function notify(title, subtitle, body, sound)
  local script = "on run argv\n" ..
    "display notification (item 3 of argv) with title (item 1 of argv) subtitle (item 2 of argv)" ..
    (sound and (" sound name \"" .. sound .. "\"") or "") .. "\nend run"
  local r, err = rex.exec({ "/usr/bin/osascript", "-e", script, title, subtitle, body }, { timeout = 10 })
  if not r or not r.ok then
    print("notify failed: " .. tostring(err or (r and r.stderr)))
  else
    print(os.date("%H:%M:%S") .. " notified: " .. title .. " | " .. subtitle .. " | " .. body)
  end
end

rex.on("terminal.program_status_changed", function(ctx, ev)
  local p = ev.payload or ev
  if (p.id or "") ~= "" then return end            -- the program's own (root) record only
  local r = p.record or {}
  local who = AGENTS[r.effective_app or r.app or ""]
  if not who then return end
  local block = ev.block_id or ctx.block_id
  local state, prev = r.state, last[block]
  last[block] = state
  if state == prev then return end
  local title, sound
  if state == "blocked" then
    local why = ({ permission = "a permission", question = "an answer", auth = "a sign-in" })[r.kind or ""]
    title, sound = who .. " needs " .. (why or "you"), "Glass"
  elseif state == "error" then
    title, sound = who .. " hit an error", "Basso"
  elseif state == "done" and notify_done and prev == "working" then
    title = who .. " finished"
  else
    return
  end
  if front_only and not rex_in_front() then return end   -- Rex's own notification covers it
  local key = block .. state
  if sent[key] and os.time() - sent[key] < 5 then return end
  sent[key] = os.time()
  notify(title, where(ev.session_id or ctx.session_id, block), r.msg or r.title or "", sound)
end)

rex.on("block_closed", function(ctx, ev)
  local b = ev.block_id or (ev.payload or {}).block_id
  if b then last[b] = nil end
end)

print("agent-notify: listening (finished turns " .. (notify_done and "on" or "off") .. ", " .. (front_only and "only while Rex is in front" or "always") .. ")")
