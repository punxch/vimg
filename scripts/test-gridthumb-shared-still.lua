-- Run with: lua scripts/test-gridthumb-shared-still.lua [path-to-main.lua]
-- Each Yazi job gets a fresh plugin VM. Only ya.sync state, the filesystem
-- and the observable helper/display/DDS events are shared between jobs.
local path = arg[1] or "gridthumb.yazi/main.lua"
local state, files, calls, shown, requests, probes, active
local callable = true
local function scope(parent)
    local s = { parent = parent }
    function s:child() return scope(self) end
    function s:cancel() self.stopped = true end
    function s:cancelled() return self.stopped or (self.parent and self.parent:cancelled()) end
    if not callable then return s end
    return setmetatable(s, { __call = function(self)
        while not self:cancelled() do coroutine.yield() end
    end })
end
local function reset()
    state, files, calls, shown, requests, probes = {}, {}, {}, {}, {}, 0
end
local function file(name, revision)
    files[name] = { len = 123, mtime = revision }
    return { url = name, revision = revision }
end
local function cache(job)
    -- ya.file_cache hashes the file's URL, stat signature and seek position.
    return ("%s.%s.%s"):format(job.file.url, job.file.revision, job.skip)
end
Url = function(value) return value end
Err = function(...) return string.format(...) end
fs = { stat = function(url) return files[url] end }
cx = { active = { current = {}, preview = { skip = 0 } } }
rt = { preview = { image_delay = 0, max_width = 600, max_height = 480, image_quality = 75 },
       scope = function() return active.scope end }
ya = {
    file_cache = cache, dbg = function() end, sleep = function() end,
    clone = function(s) return s end,
    sync = function(fn) return function(...) return fn(state, ...) end end,
    json_decode = function()
        return { format = { duration = 120 }, streams = {{ codec_type = "video",
            codec_name = "h264", width = 640, height = 360, time_base = "1/1000" }} }
    end,
    image_show = function(jpeg)
        assert(files[jpeg], "displayed missing JPEG")
        shown[#shown+1] = jpeg
        return true
    end,
    preview_widget = function(_, err) active.err = err end,
}
ps = { pub_to = function(_, event, request)
    assert(event == "vimg-gridthumb-request")
    assert(shown[#shown] == cache(active.job), "animation submitted before this JPEG was shown")
    assert(request.codec == "h264" and request.source_time_base_denominator == 1000)
    requests[#requests+1] = request
end }
Command = function(name)
    local cmd = {}
    function cmd:arg(args) self.args = args; return self end
    function cmd:output()
        if self.args[1] ~= "preview" then
            probes = probes + 1
            return nil, "probe failed"
        end
        local output = self.args[3]
        calls[#calls+1] = output
        coroutine.yield() -- The process is running; Yazi may drop its entire job here.
        if active.fail then return { status = { success = false, code = 1 } } end
        files[output] = {len = 24}
        return { status = { success = true, code = 0 }, stdout = "metadata" }
    end
    return cmd
end
local function step(task)
    active = task
    local ok, err = coroutine.resume(task.thread)
    assert(ok, err)
end
local function start(method, source, skip)
    local task = { job = { file = source, skip = skip or 0, area = {} }, scope = scope() }
    if method == "peek" then cx.active.current.hovered = source end
    task.thread = coroutine.create(function()
        local plugin = dofile(path)
        task.ok, task.error = plugin[method](plugin, task.job)
    end)
    step(task)
    return task
end
local function finish(task)
    for _ = 1, 10 do
        if coroutine.status(task.thread) == "dead" then return end
        step(task)
    end
    error("job stayed blocked")
end

for _, owner in ipairs({"peek", "preload"}) do
    reset()
    local a = file("a.mkv", 1000)
    local first = start(owner, a)
    local second = start(owner == "peek" and "preload" or "peek", a)
    assert(#calls == 1, owner .. " first: same cold JPEG started two helpers")
    assert(#shown == 0 and #requests == 0)
    finish(first)
    finish(second)
    assert(not first.err and not second.err)
    assert(#calls == 1 and probes == 0 and #shown == 1 and #requests == 1)
end

-- Released 26.9.1 has child/cancelled but no clone or callable scope.
-- Also exercise intermediate runtimes where one of the two operations fails.
local clone, sleep = ya.clone, ya.sleep
for _, capability in ipairs({"no clone", "clone rejects scopes", "clone only"}) do
    reset()
    callable = false
    ya.clone = nil
    if capability == "clone rejects scopes" then ya.clone = function() error("unsupported scope") end end
    if capability == "clone only" then ya.clone = clone end
    ya.sleep = function(delay) if delay > 0 then coroutine.yield() end end
    local source = file("release.mkv", 1000)
    local owner = start("preload", source)
    local foreground = start("peek", source)
    step(foreground)
    assert(#calls == 1 and #shown == 0 and #requests == 0)
    finish(owner)
    finish(foreground)
    assert(owner.ok and #calls == 1 and probes == 0)
    assert(#shown == 1 and shown[1] == "release.mkv.1000.0" and #requests == 1)
end
-- v26.9.1 drops the suspended owner VM without cancelling its root scope.
reset()
local release_file = file("abandoned.mkv", 1000)
local dropped = start("preload", release_file)
local waiting_peek = start("peek", release_file)
assert(#calls == 1)
dropped = nil
collectgarbage("collect")
finish(waiting_peek)
assert(#calls == 2 and #requests == 1 and shown[1] == "abandoned.mkv.1000.0")
callable, ya.clone, ya.sleep = true, clone, sleep

-- Dropping the owner VM does not run its Lua cleanup. A surviving job must
-- acquire the same cold JPEG without a timeout or a second selection.
for _, owner in ipairs({"peek", "preload"}) do
    for _, outcome in ipairs({"withdrawn", "failed"}) do
        reset()
        local a = file("a.mkv", 1000)
        local first = start(owner, a)
        local second = start(owner == "peek" and "preload" or "peek", a)
        assert(#calls == 1)
        if outcome == "withdrawn" then
            first.scope:cancel() -- abandon the suspended coroutine as Yazi does
        else
            first.fail = true
            finish(first)
            assert(first.err or first.error, "owner did not observe the extraction error")
        end
        step(second)
        assert(#calls == 2 and calls[1] == calls[2] and not files[calls[1]])
        finish(second)
        assert(files[calls[2]] and not second.err and not second.error)
        if owner == "peek" then
            assert(second.ok and #shown == 0 and #requests == 0, "preload took foreground actions")
        else
            assert(#shown == 1 and #requests == 1)
        end
    end
end

-- A cancelled follower does not cancel the owner or other followers.
reset()
local a = file("a.mkv", 1000)
local first = start("preload", a)
local withdrawn = start("peek", a)
local selected = start("peek", a)
withdrawn.scope:cancel()
finish(first)
finish(selected)
assert(#calls == 1 and probes == 0 and #shown == 1 and #requests == 1)

-- Yazi preloads position zero. While that helper is paused, the foreground
-- scroll and an adjacent file's preloader can both finish independently.
reset()
a = file("a.mkv", 1000)
local b = file("b.mkv", 1000)
first = start("preload", a)
local position = start("peek", a, 20)
local neighbor = start("preload", b)
finish(neighbor)
assert(neighbor.ok and #shown == 0 and #requests == 0)
finish(position)
assert(#calls == 3 and not position.err and shown[1] == "a.mkv.1000.20" and #requests == 1)
assert(files["a.mkv.1000.20"] and files["b.mkv.1000.0"] and not files["a.mkv.1000.0"])
finish(first)
assert(first.ok and #calls == 3 and #shown == 1 and #requests == 1)

-- Replace the source at the same URL while an older preloader is running.
reset()
first = start("preload", file("a.mkv", 1000))
selected = start("peek", file("a.mkv", 1001))
finish(selected)
assert(#calls == 2 and shown[1] == "a.mkv.1001.0" and not files["a.mkv.1000.0"])
assert(requests[1].source_modified_s == 1001)
finish(first)
assert(first.ok and #requests == 1)
print("gridthumb shared JPEG: both arrival orders, cancellation, failure, independent positions, neighbors and revisions passed")
