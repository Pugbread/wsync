-- Exercise the actual URL construction, HTTP error handling and discovery
-- over a Studio double that rejects numeric addresses. No sockets or Studio.
local Discovery = require(ref("Discovery"))
local Policy = Discovery.Policy
local Broker = require(ref("Broker"))
local Transport = require(ref("Transport"))

-- All fake requests complete synchronously. Preserve nil first results and
-- extra values so a failed broker scan can still deliver its diagnostic.
local function settled(ok, ...)
	local values = table.pack(...)
	return {
		await = function()
			return ok, table.unpack(values, 1, values.n)
		end,
		expect = function()
			assert(ok, tostring(values[1]))
			return table.unpack(values, 1, values.n)
		end,
		andThen = function(self, fn)
			if not ok then
				return self
			end
			return settled(true, fn(values[1]))
		end,
		catch = function(self, fn)
			if ok then
				return self
			end
			return settled(true, fn(values[1]))
		end,
	}
end
function Fakes.Promise.new(executor)
	local result
	executor(function(...)
		result = settled(true, ...)
	end, function(...)
		result = settled(false, ...)
	end)
	return assert(result)
end

for _, host in { "LOCALHOST", "127.0.0.1", "0.0.0.0", "::1", "[::1]" } do
	local manual = Policy.candidates({ host = host, port = 8123, https = true, autoDiscover = false })
	assert(#manual == 1 and manual[1].host == "localhost" and manual[1].port == 8123 and manual[1].https)
end
local remote = Policy.candidates({ host = "example.test", port = 7978, autoDiscover = true })
assert(remote[1].host == "example.test" and remote[2].host == "localhost" and remote[2].port == 7978)

game.GameId, game.PlaceId = 42, 88
Fakes.configValues.Host = "127.0.0.1"
Fakes.configValues.Port = 7978
Fakes.configValues.AutoDiscover = true
local http = Fakes.services.HttpService
local folderId = string.rep("a", 32)
local hello = { broker = true, projectInit = true, folders = { { id = folderId, name = "Projects" } } }
local requests, posted = {}, nil
local routes = { [7968] = hello }
local function passthrough(_, body)
	if body == "invalid JSON" then
		error(body)
	end
	return body
end
http.JSONEncode, http.JSONDecode = passthrough, passthrough
function http:RequestAsync(request)
	table.insert(requests, request.Url)
	local port, path = request.Url:match("^http://localhost:(%d+)(/.*)$")
	if not port then
		error("Blocked private IP")
	end
	local body = routes[tonumber(port)]
	if not body then
		error("HttpError: ConnectFail")
	elseif body == "blocked" then
		error("Permission denied: PRIVATE_DETAILS")
	end
	if request.Method == "POST" then
		posted = request.Body
		body = { ok = true, status = "created", slug = "scratch" }
	elseif path ~= "/hello" then
		error("unexpected path")
	end
	return { Success = true, Body = body }
end

assert(Discovery.scan():expect() == nil)
assert(#requests == Policy.PORT_MAX - Policy.PORT_MIN + 1, "deduplicate the saved local port")
for i, url in requests do
	assert(url == `http://localhost:{Policy.PORT_MIN + i - 1}/hello`)
end
local first = Discovery.findBroker():expect()
assert(first.host == "localhost" and first.port == 7968)
assert(Discovery.folders(first.hello)[1].id == folderId)

-- A broken or occupied port must not hide the desktop on another port.
routes = { [7968] = "blocked", [7969] = "invalid JSON", [7970] = { protocol = 1 }, [7971] = hello }
local broker, hint = Discovery.findBroker():expect()
assert(broker.host == "localhost" and broker.port == 7971 and hint == nil)
assert(Discovery.createProject(broker, folderId):expect().slug == "scratch")
assert(requests[#requests] == "http://localhost:7971/projects/init")
assert(posted.gameId == 42 and posted.placeId == 88 and posted.folderId == folderId)
routes[7979] = { protocol = 1, name = "Scratch", gameId = 42, placeIds = { 88 } }
local match = Discovery.waitForDaemon():expect()
assert(match.host == "localhost" and match.port == 7979)
assert(Transport.detect(match.host, match.port, false):expect().host == "localhost")

routes = { [7968] = "blocked" }
local missing, issue = Discovery.findBroker():expect()
assert(missing == nil and issue:find("localhost") and not issue:find("PRIVATE_DETAILS"))
local scanning = Policy.step(Policy.initialState(), { kind = "start" })
local failed =
	Policy.step(scanning, { kind = "scan-none-no-broker", generation = scanning.generation, message = issue })
local description = Policy.describe(failed, {})
assert(description.status == issue and description.action == "Refresh")
assert(Broker.connectionHint({ statusCode = 429 }):find("Wait"))
assert(Broker.connectionHint({ statusCode = 404, message = "permission denied" }) == nil)
assert(Broker.connectionHint("ConnectFail") == nil)
local count = #requests
assert(Discovery.findBroker(function()
	return false
end):expect() == nil and #requests == count)
