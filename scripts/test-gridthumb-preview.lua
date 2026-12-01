-- Run with: lua scripts/test-gridthumb-preview.lua
-- Exercise the combined helper, per-file fallback, cache reuse and DDS metadata.
local state, calls, meta, output, image, events, sent
local original = { format = { duration = "12.500000" }, streams = {
    { codec_type = "video", codec_name = "h264", width = 1920, height = 1080,
      time_base = "1/1000", disposition = { attached_pic = 0 } },
} }
local function reset()
    state, calls, meta, image, events, sent = {}, {}, original, false, {}, nil
    output = { status = { success = true, code = 0 }, stdout = "json" }
end
reset()
Url = function(value)
    if not value:match("%.stage%-%d+$") then return value end
    return setmetatable({ join = function(_, name) return value .. "/" .. name end },
        { __tostring = function() return value end })
end
Err = function(...) return string.format(...) end
cx = { active = { current = { hovered = { url = "a video.mkv" } } } }
rt = { preview = {max_width=600,max_height=900,image_quality=75} }
ya = {
    sync = function(fn) return function(...) return fn(state, ...) end end,
    json_decode = function() return meta end,
    file_cache = function() return "cache" end,
    dbg = function() end,
    emit = function(name, args) events[#events+1] = {name, args} end,
}
fs = { cha = function(path)
    if path == "a video.mkv" then return {len=123,mtime=1000} end
    if path == "cache" and image then return {len=12} end
end }
local stages, pending, payload, paused, reject_replace = {}, {}, nil, false, false
fs.create = function(kind, path)
    assert(kind == "dir")
    path = tostring(path)
    if stages[path] then return false, {kind = "AlreadyExists"} end
    stages[path] = true
    return true
end
fs.write = function(path, bytes)
    assert(not pending[path], "two writers opened the same temporary file")
    pending[path] = bytes
    if paused then coroutine.yield(path) end
    return true
end
fs.rename = function(path, target)
    assert(target == "cache" and pending[path])
    if image and reject_replace then return false, {kind = "PermissionDenied"} end
    image, pending[path] = pending[path], nil
    return true
end
fs.remove = function(kind, path)
    assert(kind == "dir_all" and stages[tostring(path)])
    stages[tostring(path)], pending[path:join("preview.jpg")] = nil, nil
    return true
end
ps = { pub_to = function(_, _, body) sent = body end }
Command = function(name)
    local command = { name = name, args = {} }
    calls[#calls+1] = command
    function command:arg(args)
        for _, value in ipairs(args) do self.args[#self.args+1] = value end
        return self
    end
    function command:output()
        if self.name == "ffmpeg" or self.name:match("[/\\]ffmpeg%.exe$") then
            assert(self.args[#self.args] == "pipe:1")
            return { status = {success=true}, stdout = payload or "JPEG" }
        end
        if output and output.status.success and meta and meta.preview_written then image = true end
        return output
    end
    function command:status()
        -- image2's atomic_writing mode derives its temporary name from the target.
        if paused then coroutine.yield(self.args[#self.args] .. ".tmp") end
        image = payload or "JPEG"
        return {success=true, code=0}
    end
    return command
end
local plugin = dofile(arg[1] or "gridthumb.yazi/main.lua")
local probes = 0
plugin.list_preview_meta = function() probes = probes+1; return original end
local job = { file = {url="a video.mkv"}, skip=0 }
original.native_preview, original.preview_written = true, true
assert(plugin:preload(job))
assert(#calls == 1 and probes == 0 and calls[1].args[1] == "preview")
local args = calls[1].args
assert(args[2] == "--output" and args[3] == "cache" and args[#args-1] == "--" and args[#args] == job.file.url)
plugin:generate_avif(job, "cache.avif")
assert(sent.duration_s == 12.5 and sent.codec == "h264" and sent.source_time_base_denominator == 1000)
assert(plugin:preload(job) and #calls == 1 and probes == 1, "existing static image must skip combined helper and extraction")

reset()
original.preview_written = false
assert(plugin:preload(job) and #calls == 2 and calls[2].name == "ffmpeg" and probes == 1,
    "per-file fallback must reuse metadata without another probe")
assert(state.gridthumb_preview_available ~= false)
image = false
original.preview_written = true
assert(plugin:preload(job) and #calls == 3 and calls[3].name == "gridthumb")

for _, mode in ipairs({"missing", "old", "standard"}) do
    reset()
    if mode == "missing" then output = nil
    elseif mode == "old" then output.status = {success=false,code=2}
    else meta = {native_preview=false,native_probe=false} end
    assert(plugin:preload(job) and state.gridthumb_preview_available == false)
    local count = #calls
    image = false
    assert(plugin:preload(job) and #calls == count+1 and calls[#calls].name == "ffmpeg")
    if mode == "old" then assert(state.gridthumb_probe_available ~= false)
    else assert(state.gridthumb_probe_available == false) end
end
for _, mode in ipairs({"error", "json", "incomplete"}) do
    reset()
    if mode == "error" then output.status = {success=false,code=1}
    elseif mode == "json" then meta = nil
    else meta = {format={},streams={}} end
    assert(plugin:preload(job) and calls[#calls].name == "ffmpeg")
    assert(state.gridthumb_preview_available ~= false, "a per-file failure must not disable native capability")
end
reset()
job.skip = 91
original.preview_written = false
assert(plugin:preload(job) == false and #calls == 1)
assert(events[1][1] == "peek" and events[1][2][1] == 90 and events[1][2].upper_bound)
print("gridthumb combined preview: native, metadata reuse, cached image, fallbacks, capability cache, upper-bound passed")

-- Stand in for Yazi's filesystem and command recorder while exercising the
-- shipped plugin's actual static extraction and metadata fallback entries.
reset()
job.skip = 0
ps.sub, ps.sub_remote = function() end, function() end
local executable = arg[2] or "D:/Tools/Gridthumb test/gridthumb.exe"
local parent = executable:match("^(.*[/\\])[^/\\]+$")
local ffmpeg, ffprobe = parent .. "fallback/ffmpeg.exe", parent .. "fallback/ffprobe.exe"
local stat = fs.cha
fs.cha = function(path)
    if path == ffmpeg or path == ffprobe then return {len=123} end
    return stat(path)
end
plugin.setup(state, {gridthumb=executable})
original.preview_written = false
assert(plugin:preload(job) and calls[#calls].name == ffmpeg)
assert(plugin.list_meta(job.file.url, "format=duration") and calls[#calls].name == ffprobe)
fs.cha = stat
assert(plugin.list_meta(job.file.url, "format=duration") and calls[#calls].name == "ffprobe")

-- Two independent plugin instances share only the cache filesystem. Suspend
-- each after its private write and let the second publisher finish first.
for _, reject in ipairs({false, true}) do
    reset()
    original.preview_written = false
    reject_replace, paused = reject, true
    local function window()
        local instance = dofile(arg[1] or "gridthumb.yazi/main.lua")
        return coroutine.create(function()
            local ok, err = instance:preload(job)
            assert(ok and not err)
        end)
    end
    local a, b, window_a, window_b = window(), window(), {}, {}
    local function resume(task, owner, bytes)
        state, payload = owner, bytes
        local ok, value = coroutine.resume(task)
        assert(ok, value)
        return value
    end
    local first = resume(a, window_a, "JPEG-A")
    local second = resume(b, window_b, "JPEG-B")
    assert(first and second and first ~= second and not image)
    resume(b, window_b)
    assert(image == "JPEG-B" and pending[first] == "JPEG-A")
    resume(a, window_a)
    assert(coroutine.status(a) == "dead" and coroutine.status(b) == "dead")
    assert(image == (reject and "JPEG-B" or "JPEG-A"))
    assert(not next(stages) and not next(pending))
end
