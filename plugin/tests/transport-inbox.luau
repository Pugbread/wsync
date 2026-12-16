-- A deterministic scheduler. Leave every event callback before running
-- deferred readers. No real network, editor, or wall-clock delays.
local now = 0
os = {
	clock = function()
		return now
	end,
}
local deferred, timers, sleepers = {}, {}, {}
local function run(thread, ...)
	local ok, err = coroutine.resume(thread, ...)
	assert(ok, err)
	return thread
end
task = {
	spawn = function(fn, ...)
		return run(if type(fn) == "thread" then fn else coroutine.create(fn), ...)
	end,
	defer = function(fn, ...)
		local args = table.pack(...)
		table.insert(deferred, function()
			fn(table.unpack(args, 1, args.n))
		end)
	end,
	delay = function(seconds, fn)
		local thread = coroutine.create(fn)
		timers[thread] = now + seconds
		return thread
	end,
	wait = function(seconds)
		assert(seconds >= 1, "an idle transport must not poll")
		sleepers[coroutine.running()] = seconds
		coroutine.yield()
	end,
	cancel = function(thread)
		timers[thread], sleepers[thread] = nil, nil
		assert(coroutine.close(thread))
	end,
}
local function drain()
	while #deferred > 0 do
		table.remove(deferred, 1)()
	end
end
local function advance(seconds)
	now += seconds
	for timer, deadline in timers do
		if now >= deadline then
			timers[timer] = nil
			run(timer)
		end
	end
	drain()
end
function Fakes.Promise.new(executor)
	local result = {}
	local function settle(ok, value)
		assert(result.ok == nil, "settled twice")
		result.ok, result.value = ok, value
	end
	result.reader = task.spawn(executor, function(value)
		settle(true, value)
	end, function(err)
		settle(false, err)
	end, function(hook)
		result.cancel = hook
	end)
	return result
end

local Inbox = require(ref("Inbox"))
local queue = Inbox.new()
for index = 1, 5000 do
	Inbox.push(queue, index)
end
for index = 1, 5000 do
	assert(Inbox.pop(queue) == index)
	if index % 5 == 0 then
		Inbox.push(queue, index)
	end
end
for index = 5, 5000, 5 do
	assert(Inbox.pop(queue) == index)
end
assert(Inbox.isEmpty(queue) and next(queue.items) == nil)

Enum = { WebStreamClientType = { WebSocket = 1 }, WebStreamClientState = { Open = 1 } }
local socket
local function signal()
	local event = Fakes.Signal.new()
	-- A plain function is the fake equivalent of an RBXScriptConnection
	-- as seen by Util.clean.
	local connect = event.Connect
	function event:Connect(listener)
		local conn = connect(self, listener)
		return function()
			conn:Disconnect()
		end
	end
	return event
end
local http = Fakes.services.HttpService
function http:CreateWebStreamClient()
	socket = {
		Opened = signal(),
		Closed = signal(),
		Error = signal(),
		MessageReceived = signal(),
		Close = function(self)
			self.closed = true
		end,
		Send = function(self, frame)
			self.frame = frame
		end,
	}
	return socket
end
function http:JSONEncode(frame)
	return frame
end
function http:JSONDecode(kind)
	return { type = kind, name = "Scratch", rootRefs = {} }
end

local WebSocket = require(ref("WebSocket"))
local function new()
	return WebSocket.new("fake", 10, false)
end
local transport = new()
local Http = require(ref("Http"))
local Hex = require(ref("Hex"))
local requestedUrl
local withSource = false
function Http.getJson(url)
	requestedUrl = url
	return {
		andThen = function(_, handle)
			return handle({
				decode = function()
					local properties = if withSource then { Source = { String = "return 1" } } else nil
					return {
						id = string.rep("a", 32),
						parent = Hex.ZERO,
						class = "DataModel",
						name = "Game",
						children = {
							{
								id = string.rep("b", 32),
								name = "Module",
								class = "ModuleScript",
								meta = { keepUnknowns = true },
								properties = properties,
							},
						},
					}
				end,
			})
		end,
	}
end
local pairing = transport:getSnapshot(nil, true)
assert(requestedUrl == transport:getHttpUrl("snapshot?ref=" .. Hex.ZERO .. "&pairing=true"))
assert(Hex.encode(pairing.id) == string.rep("a", 32) and Hex.encode(pairing.parent) == Hex.ZERO)
assert(pairing.children[1].meta.keepUnknowns and next(pairing.children[1].properties) == nil)
assert(Hex.encode(pairing.children[1].id) == string.rep("b", 32))
withSource = true
local full = transport:getSnapshot()
assert(requestedUrl == transport:getHttpUrl("snapshot?ref=" .. Hex.ZERO))
assert(full.children[1].properties.Source.String == "return 1")
assert(transport:getSnapshot(nil, true).children[1].properties.Source.String == "return 1") -- older daemon
transport:getSnapshot(pairing.id)
assert(requestedUrl == transport:getHttpUrl("snapshot?ref=" .. string.rep("a", 32)))

local connected = transport:__connect()
assert(connected.ok == nil and socket.frame == nil)
socket.Opened:Fire()
assert(socket.frame == nil)
drain()
assert(socket.frame.type == "hello" and connected.ok == nil)
socket.MessageReceived:Fire("hello")
drain()
assert(connected.ok and transport.__connected and next(timers) == nil)
local pending = transport:read()
assert(pending.ok == nil and next(timers) == nil)
transport:__handleRequest({ op = "transaction_begin", request_id = 1 })
transport:__handleFrame({ type = "sync", additions = {}, updates = {}, removals = {} })
transport:__handleRequest({ op = "transaction_finish", request_id = 2 })
transport:__handleRequest({ op = "sync_barrier", request_id = 3 })
assert(pending.ok == nil and #deferred == 1)
drain()
assert(pending.ok and pending.value.DispatchRequest.request_id == 1)
assert(transport:read().value.SyncChanges)
assert(transport:read().value.DispatchRequest.request_id == 2)
assert(transport:read().value.DispatchRequest.request_id == 3)

local cancelled = transport:read()
cancelled.cancel()
assert(coroutine.close(cancelled.reader))
assert(next(transport.__queue.waiters) == nil)
local observed = transport:read()
transport:push({ DivergenceEvent = { topic = "choice-vanished" } })
drain()
assert(observed.value.DivergenceEvent.topic == "choice-vanished")
local waiting = transport:read()
socket.Closed:Fire()
drain()
assert(not transport.__connected and sleepers[waiting.reader] == 1)
transport:destroy()
sleepers[waiting.reader] = nil
run(waiting.reader)
assert(waiting.ok == false and next(sleepers) == nil)
assert(socket.closed and next(timers) == nil)

local early = new()
local open = early:__connect()
advance(11)
assert(open.ok == false and socket.closed)
local handshake = new()
local hello = handshake:__connect()
socket.Opened:Fire()
drain()
advance(11)
assert(hello.ok == false and socket.closed)

local racing = new()
local race = racing:__connect()
socket.Opened:Fire()
drain()
socket.MessageReceived:Fire("hello")
socket.Closed:Fire()
drain()
assert(race.ok == false and not racing.__connected)
local interrupted = new()
local before = interrupted:__connect()
interrupted:destroy()
drain()
assert(before.ok == false and socket.closed)

local fatal = new()
fatal.__connected = true
local blocked = fatal:read()
fatal:__handleFrame({ type = "shutdown", retryable = false, reason = "stop" })
drain()
assert(blocked.value.Disconnect.fatal and fatal:read().ok == false)
local stopping = new()
stopping.__connected = true
local last = stopping:read()
stopping:destroy()
drain()
assert(last.ok and last.value == nil and next(timers) == nil)
