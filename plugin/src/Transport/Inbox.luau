--!strict
-- A transport has one ordered stream of messages. A wake also reports a
-- change of connection state, so the reader always checks its predicate
-- again. The predicate and park happen on one thread, without a yield
-- between them. Defer resumes until the socket callback has finished.
local Inbox = {}

type Waiter = { timer: thread? }
export type Queue = {
	items: { [number]: any },
	first: number,
	last: number,
	waiters: { [thread]: Waiter },
}

function Inbox.new(): Queue
	return { items = {}, first = 1, last = 0, waiters = {} }
end

local function resume(reader: thread)
	-- A cancelled read promise closes its executor.
	if coroutine.status(reader) == "suspended" then
		task.spawn(reader)
	end
end

function Inbox.cancel(queue: Queue, reader: thread)
	local waiter = queue.waiters[reader]
	if waiter then
		queue.waiters[reader] = nil
		if waiter.timer then
			task.cancel(waiter.timer)
		end
	end
end

function Inbox.wake(queue: Queue)
	for reader in queue.waiters do
		Inbox.cancel(queue, reader)
		task.defer(resume, reader)
	end
end

function Inbox.wait(queue: Queue, deadline: number?)
	local reader = coroutine.running()
	local waiter: Waiter = { timer = nil }
	if deadline then
		local remaining = deadline - os.clock()
		if remaining <= 0 then
			return
		end
		waiter.timer = task.delay(remaining, function()
			if queue.waiters[reader] == waiter then
				queue.waiters[reader] = nil
				resume(reader)
			end
		end)
	end
	queue.waiters[reader] = waiter
	coroutine.yield()
end

function Inbox.push(queue: Queue, message: any)
	queue.last += 1
	queue.items[queue.last] = message
	Inbox.wake(queue)
end

function Inbox.isEmpty(queue: Queue): boolean
	return queue.first > queue.last
end

function Inbox.pop(queue: Queue): any
	if Inbox.isEmpty(queue) then
		return nil
	end

	local message = queue.items[queue.first]
	queue.items[queue.first] = nil
	queue.first += 1
	if Inbox.isEmpty(queue) then
		queue.first = 1
		queue.last = 0
	elseif queue.first > 1024 and queue.first * 2 > queue.last then
		-- A stream which never drains must not grow its indices forever.
		local items = {}
		table.move(queue.items, queue.first, queue.last, 1, items)
		queue.items = items
		queue.last -= queue.first - 1
		queue.first = 1
	end
	return message
end

function Inbox.clear(queue: Queue)
	table.clear(queue.items)
	queue.first = 1
	queue.last = 0
	Inbox.wake(queue)
end

return Inbox
