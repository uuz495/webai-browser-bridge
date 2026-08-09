-- Keep Atlas/Comet CDP automation from stealing keyboard focus.
-- The runner refreshes /tmp/comet_busy.d/<name> every 15 seconds while it owns a tab.

require("hs.ipc")

local AUTOMATED_APPS = {
  ["ChatGPT Atlas"] = true,
  ["Atlas"] = true,
  ["Comet"] = true,
  ["Google Chrome"] = true,
  ["Google Chrome for Testing"] = true,
  ["Chromium"] = true,
}
local BUSY_DIR = "/tmp/comet_busy.d"
local LEGACY_SENTINEL = "/tmp/comet_scraper_active"
local TTL_SECONDS = 60
local KEEP_AWAKE_POLL_SECONDS = 15
local KEEP_AWAKE_WAKE_SECONDS = 30 * 60
local lastUserApp = nil
local guardEnabled = true

local pasteSessions = {}
local browserWindowEvidence = {}
local keepAwakeActive = false
local keepAwakeLastUserActivity = 0
local keepAwakeAssertionID = nil
webaiBrowserGuardVersion = "rev51-native-window-barrier-v1"

local function pasteApps(bundleID)
  local eventApp = hs.application.get(bundleID)
  if eventApp == nil then return nil, nil end
  local activationApp = eventApp
  if bundleID == "com.openai.atlas.web" then
    activationApp = hs.application.get("com.openai.atlas") or eventApp
  end
  return eventApp, activationApp
end

local function finishPasteSession(token, expectedActivationWindowID)
  local session = pasteSessions[token]
  if session == nil then return "ok:already-finished" end
  local errors = {}
  local function record(label, fn)
    local ok, err = pcall(fn)
    if not ok then table.insert(errors, label .. ":" .. tostring(err)) end
  end
  if session.timeoutTimer ~= nil then
    record("stop-timeout", function() session.timeoutTimer:stop() end)
  end
  if expectedActivationWindowID ~= nil then
    if type(expectedActivationWindowID) ~= "number" then
      table.insert(errors, "invalid-activation-window-id")
    elseif session.activationWindowID ~= nil and session.activationWindowID ~= expectedActivationWindowID then
      table.insert(errors, "activation-window-id-mismatch")
    end
  end
  if session.previousSpace ~= nil and session.switchedSpace then
    record("restore-space", function()
      hs.spaces.gotoSpace(session.previousSpace)
      hs.timer.usleep(300000)
      if hs.spaces.focusedSpace() ~= session.previousSpace then
        error("previous Space was not restored")
      end
    end)
  end
  local restoredWindow = false
  if session.previousWindowID ~= nil then
    record("restore-window", function()
      local previousWindow = hs.window.get(session.previousWindowID)
      if previousWindow == nil then error("previous window no longer exists") end
      previousWindow:focus()
      hs.timer.usleep(150000)
      local focused = hs.window.focusedWindow()
      if focused == nil or focused:id() ~= session.previousWindowID then
        error("previous window did not regain focus")
      end
      restoredWindow = true
    end)
  end
  if not restoredWindow and session.previousApp ~= nil then
    record("restore-app", function()
      session.previousApp:activate(true)
      hs.timer.usleep(150000)
      local frontmost = hs.application.frontmostApplication()
      if frontmost == nil or frontmost:pid() ~= session.previousApp:pid() then
        error("previous application did not regain focus")
      end
    end)
  elseif restoredWindow and session.previousApp ~= nil then
    record("verify-restored-app", function()
      local frontmost = hs.application.frontmostApplication()
      if frontmost == nil or frontmost:pid() ~= session.previousApp:pid() then
        error("restored window belongs to the wrong frontmost application")
      end
    end)
  end
  if session.previousMouse ~= nil then
    record("restore-pointer", function()
      hs.mouse.absolutePosition(session.previousMouse)
      local current = hs.mouse.absolutePosition()
      if math.abs(current.x - session.previousMouse.x) > 1 or math.abs(current.y - session.previousMouse.y) > 1 then
        error("pointer position was not restored")
      end
    end)
  end
  guardEnabled = session.previousGuard
  pasteSessions[token] = nil
  if #errors > 0 then return "restore-error:" .. table.concat(errors, "|") end
  return "ok"
end

function webaiPastePrepare(bundleID, token)
  if pasteSessions[token] ~= nil then return "duplicate-session:" .. tostring(token) end
  if next(pasteSessions) ~= nil then return "busy-session" end
  local eventApp, activationApp = pasteApps(bundleID)
  if eventApp == nil or activationApp == nil then return "missing-app:" .. tostring(bundleID) end
  local previousWindow = hs.window.focusedWindow()
  pasteSessions[token] = {
    bundleID = bundleID,
    eventApp = eventApp,
    activationApp = activationApp,
    previousApp = hs.application.frontmostApplication(),
    previousWindowID = previousWindow ~= nil and previousWindow:id() or nil,
    previousGuard = guardEnabled,
    previousMouse = hs.mouse.absolutePosition(),
    previousSpace = nil,
    switchedSpace = false,
  }
  pcall(function() pasteSessions[token].previousSpace = hs.spaces.focusedSpace() end)
  pasteSessions[token].timeoutTimer = hs.timer.doAfter(30, function()
    if pasteSessions[token] ~= nil then finishPasteSession(token) end
  end)
  guardEnabled = false
  return "ok:" .. tostring(activationApp:pid()) .. ":" .. tostring(eventApp:pid())
end

local function nativeWindowCandidates(pid, targetTitle)
  local candidates = {}
  local windows = hs.window.list(true)
  if type(windows) ~= "table" then return candidates end
  for _, window in ipairs(windows) do
    local bounds = window.kCGWindowBounds
    local width = bounds and tonumber(bounds.Width)
    local height = bounds and tonumber(bounds.Height)
    if tonumber(window.kCGWindowOwnerPID) == pid
      and tonumber(window.kCGWindowLayer) == 0
      and bounds ~= nil
      and tonumber(bounds.X) ~= nil
      and tonumber(bounds.Y) ~= nil
      and width ~= nil and width >= 100
      and height ~= nil and height >= 100 then
      table.insert(candidates, {
        id = tonumber(window.kCGWindowNumber),
        name = tostring(window.kCGWindowName or ""),
        x = tonumber(bounds.X),
        y = tonumber(bounds.Y),
        width = width,
        height = height,
      })
    end
  end
  table.sort(candidates, function(left, right)
    local leftTitle = targetTitle ~= "" and left.name == targetTitle and 1 or 0
    local rightTitle = targetTitle ~= "" and right.name == targetTitle and 1 or 0
    if leftTitle ~= rightTitle then return leftTitle > rightTitle end
    return left.width * left.height > right.width * right.height
  end)
  return candidates
end

local function cachedActivationWindow(session)
  local evidence = browserWindowEvidence[session.bundleID]
  if evidence == nil or evidence.pid ~= session.activationApp:pid() then return nil end
  local spaces = nil
  pcall(function() spaces = hs.spaces.windowSpaces(evidence.window.id) end)
  if spaces == nil or #spaces == 0 then
    browserWindowEvidence[session.bundleID] = nil
    return nil
  end
  return evidence.window
end

function webaiPasteSurface(token, targetTitle, activationWindowID)
  local session = pasteSessions[token]
  if session == nil then return "missing-session:" .. tostring(token) end
  if type(activationWindowID) ~= "number" then return "invalid-activation-window-id" end
  local eventWindows = nativeWindowCandidates(session.eventApp:pid(), tostring(targetTitle or ""))
  local activationWindows = nativeWindowCandidates(session.activationApp:pid(), tostring(targetTitle or ""))
  local activationWindow = nil
  for _, candidate in ipairs(activationWindows) do
    if candidate.id == activationWindowID then
      activationWindow = candidate
      break
    end
  end
  if activationWindow == nil then return "activation-window-id-unavailable" end

  local eventWindow = nil
  if session.eventApp:pid() == session.activationApp:pid() then
    eventWindow = activationWindow
  else
    for _, candidate in ipairs(eventWindows) do
      if candidate.x >= activationWindow.x and candidate.y >= activationWindow.y
        and candidate.x + candidate.width <= activationWindow.x + activationWindow.width
        and candidate.y + candidate.height <= activationWindow.y + activationWindow.height then
        eventWindow = candidate
        break
      end
    end
  end
  session.activationWindowID = activationWindowID
  local evidence = {activationWindow = activationWindow}
  if eventWindow ~= nil then evidence.eventWindow = eventWindow end
  return "ok:" .. hs.json.encode(evidence)
end

function webaiPasteFocusedWindow(token)
  local session = pasteSessions[token]
  if session == nil then return "missing-session:" .. tostring(token) end
  -- Page.bringToFront selects the CDP target first. Activating the browser here makes the selected
  -- target's native window observable by exact CGWindow id; the paste session later restores the
  -- caller's original Space, application, window, and pointer.
  session.activationApp:activate(true)
  hs.timer.usleep(150000)
  local focused = hs.window.focusedWindow()
  if focused == nil then return "focused-window-unavailable" end
  local app = focused:application()
  if app == nil or app:pid() ~= session.activationApp:pid() then
    return "focused-window-wrong-app"
  end
  return "ok:" .. tostring(focused:id())
end

local function targetedClick(app, point)
  hs.eventtap.event.newMouseEvent(hs.eventtap.event.types.leftMouseDown, point):post(app)
  hs.timer.usleep(30000)
  hs.eventtap.event.newMouseEvent(hs.eventtap.event.types.leftMouseUp, point):post(app)
end

function webaiPasteTargeted(token, x, y)
  local session = pasteSessions[token]
  if session == nil then return "missing-session:" .. tostring(token) end
  local ok, err = pcall(function()
    if type(x) ~= "number" or type(y) ~= "number" then error("invalid paste coordinates") end
    targetedClick(session.eventApp, {x = x, y = y})
    hs.timer.usleep(100000)
    hs.eventtap.keyStroke({"cmd"}, "v", 0, session.eventApp)
    hs.timer.usleep(120000)
  end)
  if not ok then return "targeted-paste-error:" .. tostring(err) end
  return "ok:targeted"
end

function webaiPasteForeground(token, x, y, activationWindowID)
  local session = pasteSessions[token]
  if session == nil then return "missing-session:" .. tostring(token) end
  local ok, err = pcall(function()
    if type(x) ~= "number" or type(y) ~= "number" then error("invalid paste coordinates") end
    if type(activationWindowID) ~= "number" then error("invalid activation window id") end
    session.activationApp:activate(true)
    hs.timer.usleep(150000)
    local activationWindow = hs.window.get(activationWindowID)
    if activationWindow == nil then error("activation window does not exist") end
    local activationApp = activationWindow:application()
    if activationApp == nil or activationApp:pid() ~= session.activationApp:pid() then
      error("activation window belongs to a different application")
    end
    activationWindow:focus()
    hs.timer.usleep(150000)
    local focused = hs.window.focusedWindow()
    if focused == nil or focused:id() ~= activationWindowID then
      error("requested activation window did not gain focus")
    end
    session.activationWindowID = activationWindowID
    if session.previousSpace ~= nil then
      pcall(function() session.switchedSpace = hs.spaces.focusedSpace() ~= session.previousSpace end)
    end
    hs.eventtap.leftClick({x = x, y = y})
    hs.timer.usleep(100000)
    hs.eventtap.keyStroke({"cmd"}, "v", 0)
    hs.timer.usleep(120000)
  end)
  if not ok then
    finishPasteSession(token)
    return "foreground-paste-error:" .. tostring(err)
  end
  return "ok:foreground-pending"
end

function webaiPasteFinish(token)
  return finishPasteSession(token)
end

function webaiPasteFinishWindow(token, activationWindowID)
  return finishPasteSession(token, activationWindowID)
end

function webaiOpenWindowReady(token)
  local session = pasteSessions[token]
  if session == nil then return "missing-session:" .. tostring(token) end
  local windows = nativeWindowCandidates(session.activationApp:pid(), "")
  if windows[1] == nil then return "ok:waiting" end
  session.openedActivationWindow = windows[1]
  return "ok:ready"
end

function webaiOpenFinish(token)
  local session = pasteSessions[token]
  if session == nil then return "missing-session:" .. tostring(token) end
  if session.openedActivationWindow ~= nil then
    browserWindowEvidence[session.bundleID] = {
      pid = session.activationApp:pid(),
      window = session.openedActivationWindow,
    }
  end
  if session.previousSpace ~= nil then
    pcall(function()
      session.switchedSpace = hs.spaces.focusedSpace() ~= session.previousSpace
    end)
  end
  return finishPasteSession(token)
end

function webaiPasteAbort(token)
  return finishPasteSession(token)
end

local function fresh(path)
  local attributes = hs.fs.attributes(path)
  return attributes ~= nil and (os.time() - attributes.modification) < TTL_SECONDS
end

local function browserBusy()
  if fresh(LEGACY_SENTINEL) then return true end
  local attributes = hs.fs.attributes(BUSY_DIR)
  if attributes == nil or attributes.mode ~= "directory" then return false end
  for entry in hs.fs.dir(BUSY_DIR) do
    if entry ~= "." and entry ~= ".." and fresh(BUSY_DIR .. "/" .. entry) then
      return true
    end
  end
  return false
end

local function refreshKeepAwake()
  local active = browserBusy()
  local now = os.time()
  if active then
    if not keepAwakeActive then
      -- Browser work can spend hours waiting on a model. Keep the system awake while allowing the
      -- display to sleep normally; the periodic user-activity declaration supplies the requested
      -- 30-minute wake signal without creating another resident process.
      hs.caffeinate.set("system", true, true)
      keepAwakeActive = true
    end
    if keepAwakeLastUserActivity == 0 or now - keepAwakeLastUserActivity >= KEEP_AWAKE_WAKE_SECONDS then
      keepAwakeAssertionID = hs.caffeinate.declareUserActivity(keepAwakeAssertionID)
      keepAwakeLastUserActivity = now
    end
  elseif keepAwakeActive then
    hs.caffeinate.set("system", false, true)
    keepAwakeActive = false
    keepAwakeLastUserActivity = 0
    keepAwakeAssertionID = nil
  end
  return active
end

function webaiRefreshKeepAwake()
  refreshKeepAwake()
  return "ok"
end

function webaiKeepAwakeStatus()
  return hs.json.encode({
    active = keepAwakeActive,
    browser_busy = browserBusy(),
    poll_seconds = KEEP_AWAKE_POLL_SECONDS,
    wake_seconds = KEEP_AWAKE_WAKE_SECONDS,
    last_user_activity = keepAwakeLastUserActivity,
  })
end

refreshKeepAwake()
webaiKeepAwakeTimer = hs.timer.doEvery(KEEP_AWAKE_POLL_SECONDS, refreshKeepAwake)

webaiBrowserFocusGuard = hs.application.watcher.new(function(name, event, app)
  if event ~= hs.application.watcher.activated then return end
  if AUTOMATED_APPS[name] then
    if guardEnabled and browserBusy() and lastUserApp then
      pcall(function() lastUserApp:activate(true) end)
    end
  else
    lastUserApp = app
  end
end)
webaiBrowserFocusGuard:start()

hs.hotkey.bind({"ctrl", "alt", "cmd"}, "C", function()
  guardEnabled = not guardEnabled
  hs.alert.show("WebAI browser focus guard: " .. (guardEnabled and "ON" or "OFF"))
end)

hs.alert.show("WebAI Atlas/Comet focus guard active")
