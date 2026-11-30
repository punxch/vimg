-- Run with: lua scripts/test-gridthumb-scroll.lua [path-to-main.lua]
local plugin, on_sleep
local files, shown, events, requests, remote, subscriptions = {}, {}, {}, {}, {}, {}
local elapsed, version, cover = 0, 1, false
local file = { url = "video.mkv" }
cx = { active = { current = { hovered = file }, preview = { skip = 0 } } }
Url = function(path) return path end
fs = { cha = function(path) return files[path] end }
rt = { preview = { image_delay = 0 } }
ya = {
    sync = function(fn) return function(...) return fn(plugin, ...) end end,
    file_cache = function(job)
        assert(job.file == file)
        return ("v%d-%d"):format(version, job.skip)
    end,
    dbg = function() end,
    time = function() return elapsed end,
    sleep = function(delay)
        elapsed = elapsed + delay
        if delay > 0 and on_sleep then on_sleep() end
    end,
    emit = function(action, args)
        if action == "plugin" then
            local token = args[2]:match("^start (%d+)$")
            if token then
                remote["gridthumb-service-ready"] { token = tonumber(token), delivery_session = "scroll-test" }
            else
                assert(args[2]:match("^watch %d+$"))
            end
            return
        end
        assert(action == "peek")
        events[#events + 1] = args
    end,
    image_show = function(path)
        assert(files[path], "cannot display missing " .. path)
        shown[#shown + 1] = { path = path, time = elapsed }
        return true
    end,
    preview_widget = function(_, err) assert(not err) end,
}
ps = {
    sub = function(event, fn) subscriptions[event] = fn end,
    sub_remote = function(event, fn) remote[event] = fn end,
    pub_to = function(_, event, body)
        if event == "vimg-gridthumb-request" or event == "vimg-gridthumb-deliver" then
            requests[#requests + 1] = body
        end
    end,
}
plugin = dofile(arg[1] or "gridthumb.yazi/main.lua")
plugin:setup { auto_start = false }
local function meta()
    return { format = { duration = 120 }, streams = {{ disposition = { attached_pic = cover and 1 or 0 } }} }
end
plugin.list_preview_meta = meta
plugin.prepare_preview = function(job, cache)
    if job.skip <= (cover and 95 or 90) then files[cache] = { len = 30 } end
    return meta()
end
files[file.url] = { len = 123, mtime = 1000 }
local function publish()
    local avif = ("v%d-0.avif"):format(version)
    files[avif], files[avif .. ".123-1000.json"] = { len = 80 }, { len = 30 }
end
local function peek(skip)
    cx.active.preview.skip = skip
    plugin:peek { file = file, skip = skip, area = {} }
end
local function seek(skip)
    plugin:seek { file = file, units = skip - cx.active.preview.skip }
    assert(events[#events][1] == skip)
    peek(skip)
end

-- A legacy position-zero cache is an immediate ordinary hit. An old nonzero
-- animation must never be selected by a manual seek.
publish()
peek(0)
assert(#shown == 1 and shown[1].path == "v1-0.avif" and elapsed == 0)
files["v1-20.avif"], files["v1-20.avif.123-1000.json"] = { len = 80 }, { len = 30 }
seek(20)
assert(shown[2].path == "v1-20" and shown[3].path == "v1-0.avif")
assert(shown[3].time - shown[2].time >= 0.300 and #requests == 0)

-- A different source version misses the old grid. Completion while the JPEG
-- is visible must neither end the hold early nor get lost.
version = 2
on_sleep = function()
    on_sleep = nil
    assert(#requests == 1 and requests[1].cache == "v2-0.avif")
    publish()
    local count = #events
    remote["gridthumb-avif-ready"] { file = file.url, cache = "v2-0.avif" }
    assert(#events == count, "ready interrupted the visible still")
end
seek(45)
assert(shown[#shown - 1].path == "v2-45" and shown[#shown].path == "v2-0.avif")
assert(shown[#shown].time - shown[#shown - 1].time >= 0.300 - 1e-9)

-- A second window refreshes just after this window's first request completed.
-- Its worker only notifies subscribers, so the held seek must subscribe again.
local grid = "v2-0.avif"
local manifest = grid .. ".123-1000.json"

-- While the original render is still pending, the legacy client keeps its
-- subscription without sending a duplicate on a cold seek.
files[grid], files[manifest] = nil, nil
local pending_before = #requests
seek(35)
assert(shown[#shown].path == "v2-35" and #requests == pending_before + 1)
publish()

local function notify_ready(request)
    remote["gridthumb-avif-ready"] {
        file = file.url, cache = grid, session = request.session, request_id = request.request_id,
    }
end
for _, negotiate in ipairs({ false, true }) do
    plugin:setup { auto_start = negotiate }
    files[grid], files[manifest] = nil, nil
    local before = #requests
    on_sleep = function()
        on_sleep = nil
        assert(#requests == before + 1)
        publish()
        notify_ready(requests[#requests])
        files[grid], files[manifest] = nil, nil -- the other window's F5
    end
    seek(30)
    assert(shown[#shown].path == "v2-30")
    local joined = requests[#requests]
    assert(#requests == before + 2 and joined.cache == grid and not joined.refresh,
        "the held seek must join the refresh of the shared animation")
    if negotiate then assert(joined.request_id > requests[before + 1].request_id) end
    publish()
    local before_ready = #events
    notify_ready(joined)
    assert(#events == before_ready + 1 and events[#events].force and events[#events].only_if == file.url)
    peek(30)
    assert(shown[#shown].path == grid)
end

-- A superseded timer must not repaint a JPEG or an animation over a newer seek.
on_sleep = function()
    on_sleep = nil
    seek(20)
end
local count = #shown
seek(0)
assert(#shown == count + 3)
assert(shown[count + 1].path == "v2-0" and shown[count + 2].path == "v2-20")
assert(shown[count + 3].path == "v2-0.avif")
on_sleep = function()
    on_sleep = nil
    cx.active.current.hovered = { url = "document.txt" }
    subscriptions.hover()
end
count = #shown
seek(0)
assert(#shown == count + 1 and shown[#shown].path == "v2-0")
cx.active.current.hovered = file

-- Even with the shared grid hot, bounds depend on whether there is a cover.
for _, has_cover in ipairs({ false, true }) do
    cover = has_cover
    local limit = cover and 95 or 90
    seek(999)
    local correction = events[#events]
    assert(correction[1] == limit and correction.upper_bound and correction.only_if == file.url)
    peek(limit)
    assert(shown[#shown - 1].path == "v2-" .. limit and shown[#shown].path == "v2-0.avif")
end
print("gridthumb scroll: shared grid, positional JPEG, held and superseded seeks, source revision and both bounds passed")
