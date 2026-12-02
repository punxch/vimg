local M = {}
local media_descriptors = {}
local function active_tab()
	return cx.active or cx.tab
end
local function file_stat(url)
	return (fs.stat or fs.cha)(url)
end
-- The static frame follows the seek position. The service's grid always
-- samples the entire video, so keep the existing position-zero AVIF key.
local function preview_caches(file, skip)
	local still = ya.file_cache { file = file, skip = skip }
	if not still then return end
	local base = skip == 0 and still or ya.file_cache { file = file, skip = 0 }
	if base then return still, Url(tostring(base) .. ".avif") end
end
local fallback_directory = ya.sync(function(state) return state.fallback_dir end)
local function ffmpeg_tool(name)
	local directory = fallback_directory()
	if directory then
		local path = directory .. name .. ".exe"
		if file_stat(Url(path)) then
			return path
		end
	end
	return name
end
local gridthumb_preview_available = ya.sync(function(state, available)
	if available ~= nil then
		state.gridthumb_preview_available = available
	end
	return state.gridthumb_preview_available ~= false, state.preview_helper, state.gridthumb or "gridthumb"
end)
local set_preview_helper = ya.sync(function(state, helper)
	state.preview_helper = helper
end)
local helper_extensions = { mkv = true, webm = true, mp4 = true, mov = true,
	m4v = true, m4a = true, ["3gp"] = true, ["3g2"] = true, mj2 = true }
local gridthumb_probe_available = ya.sync(function(state, available)
	if available ~= nil then
		state.gridthumb_probe_available = available
	end
	return state.gridthumb_probe_available ~= false, state.gridthumb or "gridthumb"
end)
local function cancel_stale_preview(state)
	local hovered = active_tab().current.hovered
	if state.still and (not hovered or state.still.file ~= tostring(hovered.url)) then state.still = nil end
	if state.preview and (not hovered or state.preview.file ~= tostring(hovered.url)) then
		ps.pub_to(0, "vimg-gridthumb-cancel", { cache = state.preview.cache, request_id = state.preview.request_id })
		state.preview, state.pending, state.delivery = nil, nil, nil
	end
end

-- A forced peek for DDS completion must not interrupt positional feedback.
-- Keep only the newest interaction; Yazi cancels the previous peek on seek.
local function expect_still(state, file, skip, hold)
	state.still_sequence = (state.still_sequence or 0) + 1
	state.still = { file = tostring(file), skip = skip, token = state.still_sequence, hold = hold }
end

local requested_still = ya.sync(function(state, file, skip)
	local s = state.still
	if s and s.file == file and s.skip == skip then return s.token, s.hold end
end)

local finish_still = ya.sync(function(state, token)
	local s = state.still
	if not s or s.token ~= token then return false end
	state.still = nil
	local tab = active_tab()
	local hovered = tab.current.hovered
	return hovered and tostring(hovered.url) == s.file and tab.preview.skip == s.skip, s.completed
end)

local clamp_still = ya.sync(function(state, token, limit)
	local s = state.still
	if not s or s.token ~= token then return end
	s.skip = limit
	ya.emit("peek", { limit, only_if = Url(s.file), upper_bound = true, force = true })
end)

local function peek_when_ready(state, hovered)
	local s = state.still
	if s and s.file == tostring(hovered.url) and s.skip == active_tab().preview.skip then
		s.completed = true
		return
	end
	ya.emit("peek", { only_if = hovered.url, force = true })
end

local function discover_service(state, request)
	state.pending = request
	if not state.service_starting then
		state.service_starting = true
		state.service_token = (state.service_token or 0) + 1
		ya.emit("plugin", { "gridthumb", "start " .. state.service_token })
	end
end

local function now_seconds()
	local now = ya.time()
	return type(now) == "number" and now or now.unix
end

local function schedule_watch(state)
	state.watch_token = (state.watch_token or 0) + 1
	ya.emit("plugin", { "gridthumb", "watch " .. state.watch_token })
end

local function publish_current_request(state, request)
	cancel_stale_preview(state)
	local hovered = active_tab().current.hovered
	if not hovered or request.file ~= tostring(hovered.url) then return end
	state.preview = request
	request.latest = true
	if not state.delivery_session then
		request.session, request.request_id = nil, nil
		return ps.pub_to(0, "vimg-gridthumb-request", request)
	end
	if not request.request_id then
		-- Seed from the wall clock so reopening Yazi with an explicit client ID
		-- also advances beyond this sender's last receipt in the live service.
		state.sequence = math.max((state.sequence or 0) + 1, math.floor(now_seconds() * 1e6))
		request.request_id = state.sequence
	end
	request.session = state.delivery_session
	state.delivery = { request = request, answered = false, deadline = now_seconds() + 0.5 }
	ps.pub_to(0, "vimg-gridthumb-deliver", request)
	schedule_watch(state)
end

local publish_avif_request = ya.sync(function(state, request)
	if not state.auto_start then return publish_current_request(state, request) end
	cancel_stale_preview(state)
	local hovered = active_tab().current.hovered
	if not hovered or request.file ~= tostring(hovered.url) then return end
	local current = state.pending or (state.delivery and state.delivery.request)
	if current and current.cache == request.cache and not request.refresh then
		-- The previous watch may have been cancelled from Yazi's task list.
		-- Keep the existing receipt deadline and the original request number.
		if state.delivery then schedule_watch(state) end
		return
	end
	state.delivery = nil
	state.preview = request
	if state.delivery_session then return publish_current_request(state, request) end
	discover_service(state, request)
end)

-- After acceptance, a slow capture keeps its place. Querying the same request
-- returns its current receipt; renegotiate only when that service stops replying.
local watch_delivery = ya.sync(function(state, token)
	if token ~= state.watch_token then return false end
	cancel_stale_preview(state)
	local delivery = state.delivery
	if not delivery then return false end
	local now = now_seconds()
	if now < delivery.deadline then return math.min(0.5, delivery.deadline - now) end
	if not delivery.answered then
		state.delivery_session, state.delivery = nil, nil
		discover_service(state, delivery.request)
		return false
	end
	delivery.answered, delivery.deadline = false, now + 0.5
	ps.pub_to(0, "vimg-gridthumb-deliver", delivery.request)
	return 0.5
end)

local service_probe = ya.sync(function(state, token, finish)
	if token == state.service_token and not state.pending then state.service_starting = false end
	local ready = not state.service_starting or token ~= state.service_token
	if ready then
		return true
	elseif finish then
		state.service_starting = false
		state.pending = nil
		return false
	elseif state.service_starting then
		ps.pub_to(0, "vimg-gridthumb-ping", { token = state.service_token })
	end
	return not state.service_starting, state.gridthumb or "gridthumb", state.service_args or {}, state.ya
end)

local refresh_target = ya.sync(function()
	local hovered = active_tab().current.hovered
	local mime = hovered and hovered:mime()
	if mime and mime:match("^video/") then
		local skip = active_tab().preview.skip or 0
		local cache, avif = preview_caches(hovered.bare or hovered, skip)
		return {
			file = { url = hovered.url },
			skip = skip,
			cache = cache,
			avif = avif,
		}
	end
end)

local refresh_peek = ya.sync(function(state, file, skip)
	local tab = active_tab()
	local hovered = tab.current.hovered
	if not hovered or tostring(hovered.url) ~= file or tab.preview.skip ~= skip then return end
	local s = state.still
	if not s or s.file ~= file or s.skip ~= skip then expect_still(state, file, skip, false) end
	ya.emit("peek", { only_if = Url(file), force = true })
end)

local function source_descriptor(url)
	local cha = file_stat(url)
	if not cha or not cha.len or not cha.mtime then
		return nil
	end
	local modified = type(cha.mtime) == "number" and cha.mtime or cha.mtime.unix
	if not modified then
		return nil
	end
	return { size = cha.len, modified_s = math.floor(modified) }
end

local function avif_is_current(file_url, cache_avif)
	local source = source_descriptor(file_url)
	if not source then
		return false
	end
	local cha_avif = file_stat(cache_avif)
	local manifest = Url(string.format("%s.%d-%d.json", tostring(cache_avif), source.size, source.modified_s))
	local cha_manifest = file_stat(manifest)
	return cha_avif and cha_avif.len > 0 and cha_manifest and cha_manifest.len > 0
end

local function media_descriptor(url, meta)
	local source = source_descriptor(url)
	if not source then
		return nil
	end
	local descriptor = {
		size = source.size,
		modified_s = source.modified_s,
		duration_s = tonumber(meta.format.duration),
	}
	local video_stream, video_stream_count
	for _, stream in ipairs(meta.streams or {}) do
		if stream.codec_type == "video" and stream.width and stream.height
			and not (stream.disposition and stream.disposition.attached_pic == 1) then
			video_stream = video_stream or stream
			video_stream_count = (video_stream_count or 0) + 1
		end
	end
	if video_stream then
		descriptor.width = video_stream.width
		descriptor.height = video_stream.height
		-- FFmpeg chooses its default video stream. A time base is only safe to
		-- reuse without probing when there is exactly one non-cover video stream.
		if video_stream_count == 1 then
			descriptor.codec = video_stream.codec_name
			local numerator, denominator = (video_stream.time_base or ""):match("^(%d+)/(%d+)$")
			numerator, denominator = tonumber(numerator), tonumber(denominator)
			if numerator and denominator and numerator > 0 and denominator > 0
				and numerator <= 2147483647 and denominator <= 2147483647 then
				descriptor.source_time_base_numerator = numerator
				descriptor.source_time_base_denominator = denominator
			end
		end
	end
	return descriptor
end

local function delivery_result(state, body, status)
	local delivery = state.delivery
	local request = delivery and delivery.request or state.pending
	if not request or not body or not request.request_id or request.request_id ~= body.request_id
		or request.session ~= body.session then return end
	if status == "accepted" then
		if delivery then delivery.answered, delivery.deadline = true, now_seconds() + 2 end
		return
	end
	state.pending, state.delivery = nil, nil
	local hovered = active_tab().current.hovered
	if not hovered or tostring(hovered.url) ~= request.file then return end
	if status == "ready" then
		peek_when_ready(state, hovered)
	elseif status == "busy" then
		ya.notify { title = "gridthumb", content = "Preview service is busy", level = "warn", timeout = 3 }
	elseif status == "failed" then
		ya.notify { title = "gridthumb", content = body.error or "Preview generation failed", level = "error", timeout = 5 }
	end
end

function M:setup(options)
	options = options or {}
	self.gridthumb = options.gridthumb or options.vimg or "gridthumb"
	-- Only derive executable paths from a configured absolute Windows path.
	self.fallback_dir = nil
	if self.gridthumb:match("^%a:[/\\]") or self.gridthumb:match("^[/\\][/\\]") then
		local parent = self.gridthumb:match("^(.*[/\\])[^/\\]+$")
		if parent then self.fallback_dir = parent .. "fallback/" end
	end
	self.ya = options.ya
	self.auto_start = options.auto_start ~= false
	self.service_args = options.service_args or {}
	self.preview_helper = options and options.preview_helper or nil
	ps.sub("hover", function() cancel_stale_preview(self) end)
	ps.sub("tab", function()
		self.still = nil
		cancel_stale_preview(self)
	end)
	ps.sub_remote("gridthumb-service-ready", function(body)
		if not self.service_starting or not body or body.token ~= self.service_token then
			return
		end
		self.service_starting = false
		self.delivery_session = body.delivery_session
		local request = self.pending
		self.pending = nil
		if request then
			publish_current_request(self, request)
		end
	end)
	ps.sub_remote("gridthumb-delivery", function(body)
		if body then delivery_result(self, body, body.status) end
	end)
	ps.sub_remote("gridthumb-avif-failed", function(body) delivery_result(self, body, "failed") end)
	ps.sub_remote("gridthumb-avif-ready", function(body)
		if body and body.request_id then return delivery_result(self, body, "ready") end
		if self.delivery or (self.pending and self.pending.request_id) then return end
		local hovered = active_tab().current.hovered
		if hovered and body and body.file == tostring(hovered.url) then
			ya.dbg("[gridthumb] avif ready:", tostring(body.cache))
			-- The source file is unchanged, but its animated cache is now ready.
			-- Force a new peek without resetting the current preview position.
			peek_when_ready(self, hovered)
		end
	end)
end

function M:start_service(token)
	-- Probe before launching so other Yazi instances reuse the running service.
	for _ = 1, 3 do
		if service_probe(token) then
			return
		end
		ya.sleep(0.1)
	end
	local ready, executable, args, ya_executable = service_probe(token)
	if ready then
		return
	end
	local command = ya.quote(executable) .. " serve"
	if ya_executable then
		command = command .. " --ya " .. ya.quote(ya_executable)
	end
	for _, arg in ipairs(args) do
		command = command .. " " .. ya.quote(tostring(arg))
	end
	-- Yazi owns detachment and quoting; a dropped Command child would be killed.
	ya.emit("shell", { command, orphan = true })
	for _ = 1, 50 do
		ya.sleep(0.1)
		if service_probe(token) then
			return
		end
	end
	if service_probe(token, true) then return end
	ya.notify { title = "gridthumb", content = "Preview service did not respond: " .. executable .. "; check gridthumb and ya versions/PATH", level = "error", timeout = 8 }
end

local function refresh_preview(self)
	local target = refresh_target()
	if not target then
		return
	end
	local cache = target.cache
	if not cache then
		return
	end
	local avif = target.avif
	local paths = { cache, avif }
	local source = source_descriptor(target.file.url)
	if source then
		paths[#paths + 1] = Url(string.format("%s.%d-%d.json", tostring(avif), source.size, source.modified_s))
	end
	for _, path in ipairs(paths) do
		local ok, err = fs.remove("file", path)
		if not ok and err and err.kind ~= "NotFound" then
			return ya.notify { title = "gridthumb", content = "Cannot clear preview cache: " .. tostring(err), level = "error", timeout = 5 }
		end
	end
	media_descriptors[tostring(target.file.url)] = nil
	-- Force regeneration even if a previous capture republishes its cache while
	-- these files are being removed. The service coalesces in-flight refreshes.
	self:generate_avif(target, avif, true)
	refresh_peek(tostring(target.file.url), target.skip)
end

function M:peek(job)
	local start = os.clock()
	local cache, cache_avif = preview_caches(job.file, job.skip)
	if not cache then return end
	local token, hold = requested_still(tostring(job.file.url), job.skip)
	local function show_animation()
		local _, err = ya.image_show(cache_avif, job.area)
		return ya.preview_widget(job, err)
	end
	if not token and avif_is_current(job.file.url, cache_avif) then
		ya.sleep(math.max(0, rt.preview.image_delay / 1000 + start - os.clock()))
		return show_animation()
	end

	local ok, err = self:prepare_still(job, cache, token)
	if not ok or err then
		if token and err and finish_still(token) and avif_is_current(job.file.url, cache_avif) then
			return show_animation()
		end
		return ya.preview_widget(job, err)
	end

	ya.sleep(math.max(0, rt.preview.image_delay / 1000 + start - os.clock()))
	local _, err = ya.image_show(cache, job.area)
	ya.preview_widget(job, err)

	-- Submit before waiting so the service can render while the JPEG is visible.
	local ready = self:generate_avif(job, cache_avif)
	if token then
		if hold and not err then ya.sleep(0.300) end
		local current, completed = finish_still(token)
		if not current then return end
		-- After a deferred completion, another window's F5 may have removed
		-- the grid. Rejoin that render, just as for a previously cached grid.
		if ready or completed then
			ready = self:generate_avif(job, cache_avif)
		else
			ready = avif_is_current(job.file.url, cache_avif)
		end
	end
	if ready then return show_animation() end
end

function M:seek(job)
	local h = active_tab().current.hovered
	if h and h.url == job.file.url then
		local skip = math.max(0, active_tab().preview.skip + job.units)
		expect_still(self, h.url, skip, true)
		ya.emit("peek", {
			skip,
			only_if = job.file.url,
			force = true,
		})
	end
end

function M:preload(job)
	ya.dbg("[gridthumb] preload:", tostring(job.file.url))
	local cache, cache_avif = preview_caches(job.file, job.skip)
	if not cache or avif_is_current(job.file.url, cache_avif) then return true end
	return self:prepare_still(job, cache)
end

-- ya.file_cache includes the source URL, stat signature and scroll position.
-- Keep only overlapping preparations in the shared Yazi VM. A child scope
-- wakes the followers even if Yazi drops the owner's VM inside Command:output().
local join_still = ya.sync(function(state, key, ticket, caller)
	state.preparing = state.preparing or {}
	state.still_waiters = state.still_waiters or {}
	for k, v in pairs(state.preparing) do
		if v.done:cancelled() then state.preparing[k] = nil end
	end
	for k, v in pairs(state.still_waiters) do
		if v.scope:cancelled() then state.still_waiters[k] = nil end
	end
	if ticket then
		local waiter = state.still_waiters[ticket]
		if waiter and not waiter.work.done:cancelled() then return ticket, false end
		state.still_waiters[ticket] = nil
		if waiter and waiter.work.result then return nil, nil, waiter.work.result end
	end

	state.still_ticket = (state.still_ticket or 0) + 1
	local id, work = state.still_ticket, state.preparing[key]
	if work then
		state.still_waiters[id] = { scope = caller, work = work }
		local cloned, signal = pcall(ya.clone, work.done)
		return id, cloned and signal or false
	end
	-- Older Yazi does not propagate the caller's scope into a sync block.
	state.preparing[key] = { id = id, done = caller:child() }
	return id
end)

local complete_still = ya.sync(function(state, key, id, result)
	local work = state.preparing[key]
	if not work or work.id ~= id then return end
	work.result = result
	state.preparing[key] = nil
	work.done:cancel()
end)

-- Reserve a private directory on the cache volume. Two Yazi processes may
-- finish the same frame together, and neither may touch the other's staging file.
local function publish_fallback_jpeg(cache, jpeg)
	local index, directory = 0, nil
	repeat
		index = index + 1
		directory = Url(("%s.stage-%d"):format(tostring(cache), index))
		local created, err = fs.create("dir", directory)
		if created then break end
		if not err or err.kind ~= "AlreadyExists" then return false, err end
	until false
	local temporary = directory:join("preview.jpg")
	local ok, err = fs.write(temporary, jpeg)
	if ok then
		ok, err = fs.rename(temporary, cache)
		if not ok then
			local winner = file_stat(cache)
			if winner and winner.len > 0 then ok, err = true, nil end
		end
	end
	local removed, cleanup_err = fs.remove("dir_all", directory)
	if not removed then
		ya.err(("[gridthumb] Cannot remove JPEG staging directory %s: %s"):format(tostring(directory), tostring(cleanup_err)))
	end
	return ok, err
end

-- v26.9.1 can drop the preview VM without cancelling rt.scope().
local scope_guard = { __gc = function(guard) guard.scope:cancel() end }

local queue_jpeg_publication = ya.sync(function(state, cache, jpeg, caller)
	state.jpeg_publications = state.jpeg_publications or {}
	-- Runtimes without a job scope cannot report that a result was abandoned.
	local now = now_seconds()
	for id, publication in pairs(state.jpeg_publications) do
		if publication.ok ~= nil and ((publication.caller and publication.caller:cancelled())
			or (publication.finished and now - publication.finished > 60)) then
			state.jpeg_publications[id] = nil
		end
	end
	state.jpeg_publication_id = (state.jpeg_publication_id or 0) + 1
	local id = state.jpeg_publication_id
	state.jpeg_publications[id] = { cache = cache, jpeg = jpeg, caller = caller }
	-- Dispatch without the caller's scope. The filesystem transaction runs
	-- in the main plugin VM even if a hover change destroys the waiter.
	ya.emit("plugin", { "gridthumb", "publish-jpeg " .. id, mode = "sync" })
	return id
end)

local jpeg_publication_result = ya.sync(function(state, id)
	local publication = state.jpeg_publications[id]
	if not publication then return false, "JPEG publication result expired" end
	if publication.ok == nil then return end
	state.jpeg_publications[id] = nil
	return publication.ok, publication.message
end)

--- Bind `plugin gridthumb refresh` to a key in keymap.toml.
function M:entry(job)
	if job.args[1] == "start" then
		return self:start_service(tonumber(job.args[2]))
	elseif job.args[1] == "watch" then
		local token = tonumber(job.args[2])
		while true do
			local delay = watch_delivery(token)
			if not delay then return end
			ya.sleep(delay)
		end
	elseif job.args[1] == "publish-jpeg" then
		local id = tonumber(job.args[2])
		local publication = self.jpeg_publications and self.jpeg_publications[id]
		if not publication or not publication.jpeg then return end
		local jpeg = publication.jpeg
		publication.jpeg = nil
		ya.async(function()
			local ran, ok, err = pcall(publish_fallback_jpeg, Url(publication.cache), jpeg)
			if publication.caller and publication.caller:cancelled() then
				self.jpeg_publications[id] = nil
			else
				if not ran then ok, err = false, ok end
				publication.ok, publication.message = ok, err and tostring(err)
				if not publication.caller then publication.finished = now_seconds() end
			end
		end)
	elseif job.args[1] == "refresh" then
		return refresh_preview(self)
	end
end

local function await_jpeg_publication(cache, jpeg)
	if #jpeg == 0 then return false, Err("FFmpeg produced an empty JPEG") end
	local guard = rt.scope and setmetatable({ scope = rt.scope():child() }, scope_guard)
	local id = queue_jpeg_publication(tostring(cache), jpeg, guard and guard.scope:child() or nil)
	while true do
		local ok, message = jpeg_publication_result(id)
		if ok ~= nil then
			if guard then guard.scope:cancel() end
			if ok then return true end
			return false, Err("%s", message)
		end
		ya.sleep(0.010)
	end
end

local function prepare_jpeg(self, job, cache)
	local cha = file_stat(cache)
	local meta, err
	if not (cha and cha.len > 0) then
		meta = self.prepare_preview(job, cache)
	end
	if not meta then
		meta, err = self.list_preview_meta(job.file.url)
	end
	if not meta then
		return true, err
	elseif not meta.format.duration then
		return true, Err("Failed to get video duration")
	end
	local result = { descriptor = media_descriptor(job.file.url, meta) }

	local pic = M.has_pic(meta)
	local percent = (pic and 0 or 5) + job.skip
	if percent > 95 then
		result.limit = pic and 95 or 90
		return false, nil, result
	end

	-- method 1: ffmpeg single-frame cache (skip if exists)
	local cha = file_stat(cache)
	if not (cha and cha.len > 0) then
		-- A single keyframe does not amortize hardware-device initialization.
		-- Keep decoding on the CPU; animated grids use the service's backend.
		-- Bound filter and JPEG worker startup for this single-frame command.
		-- stylua: ignore
		local cmd = Command(ffmpeg_tool("ffmpeg")):arg({
			"-v", "quiet", "-threads", 1, "-filter_threads", 1,
			"-skip_frame", "nokey",
			"-an", "-sn", "-dn",
		})

		if percent ~= 0 then
			cmd:arg { "-ss", math.floor(meta.format.duration * percent / 100) }
		end
		cmd:arg { "-i", tostring(job.file.url) }
		if percent == 0 then
			cmd:arg { "-map", "disp:attached_pic" }
		end

		-- stylua: ignore
		local output, err = cmd:arg({
			"-vframes", 1, "-threads:v", 1,
			"-q:v", 31 - math.floor(rt.preview.image_quality * 0.3),
			"-vf", string.format("scale='min(%d,iw)':'min(%d,ih)':force_original_aspect_ratio=decrease:flags=fast_bilinear", rt.preview.max_width, rt.preview.max_height),
			"-c:v", "mjpeg", "-f", "image2pipe", "pipe:1",
		}):output()

		if not output then
			return true, Err("Failed to start `ffmpeg`, error: %s", err)
		elseif not output.status.success then
			return false, Err("`ffmpeg` exited with error code: %s", output.status.code)
		end
		local ok, publish_err = await_jpeg_publication(cache, output.stdout)
		if not ok then return false, publish_err end
	end

	return true, nil, result
end

local function shared_jpeg(self, job, cache)
	if not rt or not rt.scope then return prepare_jpeg(self, job, cache) end
	local guard = setmetatable({ scope = rt.scope():child() }, scope_guard)
	local key, ticket = tostring(cache), nil
	while true do
		local done, result
		ticket, done, result = join_still(key, ticket, guard.scope:child())
		if result then
			-- A concurrent refresh may have removed the JPEG since publication.
			local cha = file_stat(cache)
			if result.limit or (cha and cha.len > 0) then return not result.limit, nil, result end
		elseif done ~= nil then
			-- v26.9.1 scopes expose cancelled() but cannot be cloned or awaited.
			if not done or not pcall(done) then ya.sleep(0.010) end
		else
			local ran, ok, err, prepared = pcall(prepare_jpeg, self, job, cache)
			complete_still(key, ticket, prepared)
			if not ran then error(ok, 0) end
			return ok, err, prepared
		end
	end
end

function M:prepare_still(job, cache, token)
	if token and job.skip <= 90 then
		local cha = file_stat(cache)
		if cha and cha.len > 0 then return true end
	end
	local ok, err, result = shared_jpeg(self, job, cache)
	if result then
		media_descriptors[tostring(job.file.url)] = result.descriptor
		if result.limit then
			if token then
				clamp_still(token, result.limit)
			else
				ya.emit("peek", { result.limit, only_if = job.file.url, upper_bound = true })
			end
		end
	end
	return ok, err
end

--- Queue AVIF generation via gridthumb serve without delaying the static preview.
function M:generate_avif(job, cache_avif, refresh)
	if not refresh and avif_is_current(job.file.url, cache_avif) then
		return true
	end

	local file_url = tostring(job.file.url)
	local source = media_descriptors[file_url] or source_descriptor(job.file.url)
	if not source then
		return
	end
	local request = {
		file = file_url,
		cache = tostring(cache_avif),
		source_size = source.size,
		source_modified_s = source.modified_s,
		refresh = refresh or nil,
	}
	if source.duration_s then
		request.duration_s = source.duration_s
	end
	if source.width and source.height then
		request.width = source.width
		request.height = source.height
	end
	if source.codec then
		request.codec = source.codec
	end
	if source.source_time_base_numerator and source.source_time_base_denominator then
		request.source_time_base_numerator = source.source_time_base_numerator
		request.source_time_base_denominator = source.source_time_base_denominator
	end
	ya.dbg("[gridthumb] DDS:", file_url, "->", tostring(cache_avif))
	publish_avif_request(request)
end

function M:spot(job)
	local rows = self:spot_base(job)
	rows[#rows + 1] = ui.Row {}

	ya.spot_table(
		job,
		ui.Table(ya.list_merge(rows, require("file"):spot_base(job)))
			:area(ui.Pos { "center", w = 60, h = 20 })
			:row(1)
			:col(1)
			:col_style(th.spot.tbl_col)
			:cell_style(th.spot.tbl_cell)
			:widths { ui.Constraint.Length(14), ui.Constraint.Fill(1) }
	)
end

function M:spot_base(job)
	local meta, err = self.list_meta(job.file.url, "format=duration:stream=codec_name,codec_type,width,height")
	if not meta then
		ya.err(tostring(err))
		return {}
	end

	local dur = meta.format.duration or 0
	local rows = {
		ui.Row({ "Video" }):style(ui.Style():fg("green")),
		ui.Row { "  Duration:", string.format("%d:%02d", math.floor(dur / 60), math.floor(dur % 60)) },
	}

	for i, s in ipairs(meta.streams) do
		if s.codec_type == "video" then
			rows[#rows + 1] = ui.Row { string.format("  Stream %d:", i), "video" }
			rows[#rows + 1] = ui.Row { "    Codec:", s.codec_name }
			rows[#rows + 1] = ui.Row { "    Size:", string.format("%dx%d", s.width, s.height) }
		elseif s.codec_type == "audio" then
			rows[#rows + 1] = ui.Row { string.format("  Stream %d:", i), "audio" }
			rows[#rows + 1] = ui.Row { "    Codec:", s.codec_name }
		end
	end
	return rows
end

function M.list_preview_meta(url)
	-- The native build probes with libav in a much smaller process. Older or
	-- unavailable gridthumb installations retain the original ffprobe path.
	local output
	local available, executable = gridthumb_probe_available()
	if available then
		output = Command(executable):arg({ "probe", "--", tostring(url) }):output()
		if not output or output.status.code == 2 then
			gridthumb_probe_available(false)
		end
	end
	if output and output.status.success then
		local meta = ya.json_decode(output.stdout)
		if type(meta) == "table" and type(meta.format) == "table"
			and tonumber(meta.format.duration) and tonumber(meta.format.duration) > 0
			and type(meta.streams) == "table" and #meta.streams > 0 then
			if meta.native_probe == false then
				gridthumb_probe_available(false)
			end
			return meta
		end
	end
	return M.list_meta(url, "format=duration:stream=codec_name,codec_type,width,height,time_base:stream_disposition=attached_pic")
end

function M.prepare_preview(job, cache)
	local available, helper, executable = gridthumb_preview_available()
	if not available then
		return
	end
	-- The private helper runtime supports the Matroska and MOV families. Keep
	-- other extensions on the full command to avoid an extra failed process.
	local extension = tostring(job.file.url):match("%.([^./\\]+)$")
	if not (extension and helper_extensions[extension:lower()]) then
		helper = nil
	end
	local args = {
		"preview", "--output", tostring(cache), "--skip", tostring(job.skip),
		"--max-width", tostring(rt.preview.max_width), "--max-height", tostring(rt.preview.max_height),
		"--quality", tostring(rt.preview.image_quality), "--", tostring(job.file.url),
	}
	local output = Command(helper or executable):arg(args):output()
	local meta
	if helper then
		if output and output.status.success then
			meta = ya.json_decode(output.stdout)
		end
		if not output or output.status.code == 2
			or (type(meta) == "table" and meta.native_preview == false) then
			-- A missing/old helper must not disable the full gridthumb capabilities.
			set_preview_helper(nil)
			output, meta = Command(executable):arg(args):output(), nil
		end
	end
	if not output then
		gridthumb_preview_available(false)
		gridthumb_probe_available(false)
		return
	elseif output.status.code == 2 then
		-- Old gridthumb may still support the separate probe command.
		gridthumb_preview_available(false)
		return
	elseif not output.status.success then
		return
	end
	meta = meta or ya.json_decode(output.stdout)
	if type(meta) ~= "table" then
		return
	elseif meta.native_preview == false then
		gridthumb_preview_available(false)
		if meta.native_probe == false then
			gridthumb_probe_available(false)
		end
		return
	end
	-- A native per-file fallback can still reuse its complete metadata. The
	-- usual cache check below decides whether FFmpeg must extract the image.
	if type(meta.format) == "table" and tonumber(meta.format.duration)
		and tonumber(meta.format.duration) > 0
		and type(meta.streams) == "table" and #meta.streams > 0 then
		return meta
	end
end

function M.list_meta(url, entries)
	local cmd = Command(ffmpeg_tool("ffprobe")):arg { "-v", "quiet" }
	if not entries:find("attached_pic", 1, true) then
		cmd:arg { "-select_streams", "v" }
	end

	local output, err = cmd:arg({ "-show_entries", entries, "-of", "json=c=1", tostring(url) }):output()
	if not output then
		return nil, Err("Failed to start `ffprobe`, error: %s", err)
	end

	local t = ya.json_decode(output.stdout)
	if not t then
		return nil, Err("Failed to decode `ffprobe` output: %s", output.stdout)
	elseif type(t) ~= "table" then
		return nil, Err("Invalid `ffprobe` output: %s", output.stdout)
	end

	t.format = t.format or {}
	t.streams = t.streams or {}
	return t
end

function M.has_pic(meta)
	for _, s in ipairs(meta.streams) do
		if s.disposition and s.disposition.attached_pic == 1 then
			return true
		end
	end
end

return M
