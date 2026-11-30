-- Run with: lua scripts/test-gridthumb-startup.lua [plugin-path]
local plugin, state, local_events, remote_events, events, sent, notifications
local alive, ticks, launched, sleep_hook, session
local now = 1000
Url = function(value) return value end
cx = { active = { current = { hovered = { url = "a.mkv" } } } }
fs = { cha = function(path)
    if path:match("%.mkv$") then return { len = 123, mtime = 1000 } end
end }
ya = {
    sync = function(fn) return function(...) return fn(state, ...) end end,
    time = function() return { unix = now } end,
    quote = function(value) return '"' .. value .. '"' end,
    dbg = function() end,
    emit = function(action, args)
        events[#events + 1] = { action, args }
        if action == "shell" then
            assert(args.orphan == true, "service must survive plugin job/Yazi exit")
            launched = launched + 1
        end
    end,
    sleep = function(seconds)
        now = now + seconds
        ticks = ticks + 1
        if launched > 0 and ticks >= 6 and alive ~= "never" then alive = true end
        if sleep_hook then sleep_hook() end
    end,
    notify = function(body) notifications[#notifications + 1] = body end,
}
ps = {
    sub = function(event, fn) local_events[event] = fn end,
    sub_remote = function(event, fn) remote_events[event] = fn end,
    pub_to = function(receiver, event, body)
        assert(receiver == 0)
        sent[#sent + 1] = { event, body, now }
        if event == "vimg-gridthumb-ping" and alive == true then
            remote_events["gridthumb-service-ready"] { token = body.token, delivery_session = session }
        end
    end,
}
plugin = dofile(arg[1] or "gridthumb.yazi/main.lua")
local function reset(options)
    state, local_events, remote_events, events, sent, notifications = {}, {}, {}, {}, {}, {}
    alive, ticks, launched, sleep_hook, session = false, 0, 0, nil, nil
    cx.active.current.hovered = { url = "a.mkv" }
    plugin.setup(state, options)
end
local function request(file, refresh)
    plugin:generate_avif({ file = { url = file or "a.mkv" } }, "cache.avif", refresh)
end
local function run_start()
    local token = assert(events[1][2][2]:match("^start (%d+)$"))
    plugin:entry { args = { "start", token } }
end
local function requests()
    local result = {}
    for _, message in ipairs(sent) do
        if message[1] == "vimg-gridthumb-request" then result[#result + 1] = message[2] end
    end
    return result
end
reset { vimg = "legacy-path" }
assert(state.gridthumb == "legacy-path")
reset { vimg = "legacy-path", gridthumb = "D:/preview tools/gridthumb.exe", ya = "D:/Yazi tools/ya.exe", service_args = { "--jobs", "2" } }
request()
assert(#requests() == 0 and #events == 1, "first request must wait for service readiness")
request(nil, true)
request() -- A following normal preview must not erase the pending refresh.
assert(#events == 1)
run_start()
assert(launched == 1 and #requests() == 1 and requests()[1].refresh)
assert(requests()[1].latest and not state.service_starting)
assert(events[2][2][1] == '"D:/preview tools/gridthumb.exe" serve --ya "D:/Yazi tools/ya.exe" "--jobs" "2"')
assert(#notifications == 0)
-- Already running: probe it without starting another executable.
request()
local token = state.service_token
plugin:entry { args = { "start", tostring(token) } }
assert(launched == 1 and #requests() == 2)
-- A service that later dies is started again on the next request.
alive, ticks = false, 0
request()
plugin:entry { args = { "start", tostring(state.service_token) } }
assert(launched == 2 and #requests() == 3)
-- Switching files while starting only publishes the latest hovered request.
reset()
request()
cx.active.current.hovered = { url = "b.mkv" }
local_events.hover()
request("a.mkv")
request("b.mkv", true)
run_start()
assert(#requests() == 1 and requests()[1].file == "b.mkv" and requests()[1].refresh)
-- A late response and an old async startup cannot affect a newer probe.
reset()
request()
remote_events["gridthumb-service-ready"] { token = 0 }
plugin:entry { args = { "start", "0" } }
assert(#requests() == 0 and launched == 0 and state.service_starting)
-- Bounded failure leaves a static preview and allows F5 to retry.
alive = "never"
run_start()
assert(#notifications == 1 and notifications[1].level == "error")
assert(not state.service_starting and state.pending == nil and #requests() == 0)
request()
assert(state.service_starting)
reset { auto_start = false }
request()
assert(#requests() == 1 and #events == 0)
print("gridthumb startup: lazy launch, ready handshake, reuse, restart, pending refresh, stale selection and timeout passed")
local function last_delivery()
    for i = #sent, 1, -1 do
        if sent[i][1] == "vimg-gridthumb-deliver" then return sent[i][2] end
    end
end
local function watch_job()
    for i = #events, 1, -1 do
        local action, args = events[i][1], events[i][2]
        if action == "plugin" and args[2]:match("^watch") then
            return { args = { "watch", args[2]:match("^watch (%d+)$") } }, i
        end
    end
    error("no watch task scheduled")
end
local function watch()
    plugin:entry(watch_job())
end
local function answer(req, status, service, reason)
    remote_events["gridthumb-delivery"] { request_id = req.request_id, session = service or req.session, status = status, error = reason }
end

-- The worker may still be sending earlier notifications when the watch retries.
do
    reset()
    alive, session = true, "cleanup"
    request()
    run_start()
    local original = assert(last_delivery())
    answer(original, "accepted")
    local sent_at_acceptance = #sent
    local reason = [[cannot remove D:\preview cache\.video.123.tmp.avif: Access is denied. (os error 5)]]
    sleep_hook = function()
        if #sent == sent_at_acceptance then return end
        local replay = assert(last_delivery())
        assert(sent[#sent][1] == "vimg-gridthumb-deliver" and replay.request_id == original.request_id)
        answer(replay, "failed", session, reason)
    end
    watch()
    assert(#sent == sent_at_acceptance + 1 and not state.delivery)
    assert(#notifications == 1 and notifications[1].level == "error" and notifications[1].content == reason)
    remote_events["gridthumb-avif-failed"] { session = session, request_id = original.request_id, error = reason }
    assert(#notifications == 1, "late detailed failure must not notify twice")
end
reset()
alive, session = true, "first"
request()
run_start()
local first = assert(last_delivery())
assert(first.request_id and first.session == session and #requests() == 0)
answer(first, "accepted")
remote_events["gridthumb-avif-ready"] { file=first.file, cache=first.cache, session=session, request_id=first.request_id }
assert(events[#events][1] == "peek" and not state.delivery)
local before = #sent
request(nil, true)
local refresh = last_delivery()
assert(#sent == before+1 and refresh.request_id > first.request_id and refresh.refresh, "warm F5 must publish immediately")
request() -- ordinary peek following the refresh
assert(#sent == before+1)
answer(first, "ready")
answer(refresh, "ready", "previous-service")
assert(state.delivery.request == refresh)
-- Missing acceptance: discover again and retry the same F5 ID.
watch()
assert(state.service_starting and state.pending == refresh)
plugin:start_service(state.service_token)
assert(last_delivery().request_id == refresh.request_id and last_delivery().refresh)
-- Service disappears after acceptance while the file remains hovered.
answer(refresh, "accepted")
local calls = 0
sleep_hook = function()
    calls = calls + 1
    if calls == 2 then alive = false end
end
watch()
assert(calls == 5 and state.pending == refresh and state.service_starting)
sleep_hook = nil
alive, session = true, "replacement"
plugin:start_service(state.service_token)
assert(last_delivery().request_id == refresh.request_id and last_delivery().session == session)
answer(refresh, "accepted", "first")
assert(not state.delivery.answered)
answer(refresh, "accepted")
-- Lost completion: the same-service status reply ends the outstanding interest.
calls = 0
sleep_hook = function()
    calls = calls + 1
    if calls == 5 then answer(refresh, "ready") end
end
watch()
assert(calls == 5 and not state.delivery and events[#events][1] == "peek")
sleep_hook = nil
request()
local abandoned = last_delivery()
cx.active.current.hovered = { url = "b.mkv" }
local_events.hover()
assert(sent[#sent][1] == "vimg-gridthumb-cancel" and sent[#sent][2].request_id == abandoned.request_id)
before = #sent
watch()
answer(abandoned, "ready")
assert(#sent == before and not state.service_starting and not state.delivery)
request("b.mkv")
local current = last_delivery()
answer(current, "busy")
assert(not state.delivery and notifications[#notifications].level == "warn")

-- Cancel one sleeping Yazi task, then switch twice. A late wake-up from the
-- second selection must not consume the current selection's recovery timeout.
reset()
alive, session = true, "running"
request()
run_start()
local first_watch, first_event = watch_job()
local cancelled = coroutine.create(function() plugin:entry(first_watch) end)
sleep_hook = coroutine.yield
assert(coroutine.resume(cancelled))
assert(coroutine.status(cancelled) == "suspended")
assert(coroutine.close(cancelled))
sleep_hook = nil
cx.active.current.hovered = { url = "b.mkv" }
local_events.hover()
request("b.mkv")
local obsolete, second_event = watch_job()
assert(second_event > first_event, "a cancelled task must not suppress the next selection's watch")
cx.active.current.hovered = { url = "c.mkv" }
local_events.hover()
request("c.mkv", true)
local current_job, third_event = watch_job()
assert(third_event > second_event)
local current_id = last_delivery().request_id
before = #events
plugin:entry(obsolete)
assert(#events == before, "a superseded watch must not rediscover the service")
plugin:entry(current_job)
assert(events[#events][2][2]:match("^start "), "current watch must recover a missing reply")
alive, session = true, "restarted"
plugin:start_service(state.service_token)
local retry = last_delivery()
assert(retry.file == "c.mkv" and retry.request_id == current_id and retry.refresh and retry.session == session)
answer(retry, "ready")
assert(events[#events][1] == "peek")

-- A second tab selects the same cache after the accepted F5's watch was cancelled.
reset()
alive, session = true, "original"
request(nil, true)
run_start()
local original_id = last_delivery().request_id
answer(last_delivery(), "accepted")
local query_due = now + 2
local old_job, old_event = watch_job()
local sleeping = coroutine.create(function() plugin:entry(old_job) end)
sleep_hook = coroutine.yield
assert(coroutine.resume(sleeping))
assert(coroutine.status(sleeping) == "suspended" and coroutine.close(sleeping))
sleep_hook = nil
alive = false
cx.active = { current = { hovered = { url = "a.mkv" } }, preview = { skip = 0 } }
local_events.tab()
now = query_due - 0.25
before = #sent
local shown, published = {}, false
rt = { preview = { image_delay = 0 } }
ya.file_cache = function() return "cache" end
ya.image_show = function(path) shown[#shown + 1] = path end
ya.preview_widget = function(_, err) assert(not err) end
plugin.prepare_still = function() return true end
local stat = fs.cha
fs.cha = function(path)
    if published and (path == "cache.avif" or path == "cache.avif.123-1000.json") then return { len = 20 } end
    return stat(path)
end
local same_key = { file = cx.active.current.hovered, skip = 0, area = {} }
plugin:peek(same_key)
assert(shown[#shown] == "cache")
local rearmed, rearmed_event = watch_job()
assert(rearmed_event > old_event, "same-cache selection must restore the cancelled watch")
assert(#sent == before, "same-cache selection must reuse the accepted F5")
plugin:entry(rearmed)
assert(#sent == before + 1 and sent[#sent][1] == "vimg-gridthumb-deliver")
assert(sent[#sent][2].request_id == original_id and sent[#sent][2].refresh)
assert(math.abs(sent[#sent][3] - query_due) < 1e-6, "reselection must preserve the original query deadline")
assert(events[#events][2][2]:match("^start "), "the unanswered query must trigger rediscovery")
session, alive = "replacement", true
plugin:start_service(state.service_token)
local replay = last_delivery()
assert(replay.session == session and replay.request_id == original_id and replay.refresh)
published = true
answer(replay, "ready")
assert(events[#events][1] == "peek" and events[#events][2].only_if == "a.mkv")
plugin:peek(same_key)
assert(shown[#shown] == "cache.avif")
print("gridthumb delivery: direct admission, retry identity, crash after acceptance, lost completion and withdrawn interest passed")
