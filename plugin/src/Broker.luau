--!strict
-- Pure rules for the desktop-broker Create Project flow (Design §9.2 as
-- amended; pinned wave-5 contract). The broker is the desktop app's helper
-- listening on `127.0.0.1:7968-7971`; its `GET /hello` answers
-- `{broker: true, projectInit: true}`, and `POST /projects/init` creates a
-- project using place metadata and an optional desktop-provided folder ID.
--
-- This module owns everything about that exchange that does not need a
-- socket: hello recognition, init-request shaping, init-response parsing,
-- and the bounded daemon-wait schedule. Discovery orchestrates the HTTP
-- side. No requires, no Roblox APIs — loadable under a standalone `luau`
-- binary for behavior tests (the WriteRules pattern).

local Broker = {}

Broker.PORT_MIN = 7968
Broker.PORT_MAX = 7971

-- After a successful init, re-scan the daemon range until the new project's
-- daemon appears: bounded, cancellable (Discovery.waitForDaemon).
Broker.WAIT_ATTEMPTS = 15
Broker.WAIT_DELAY_SECONDS = 2

export type PlaceInfo = {
	gameId: number,
	placeId: number,
	gameName: string?,
	placeName: string?,
	creatorType: string?,
	creatorId: number?,
}

export type InitOk = {
	slug: string,
	status: string,
}

--- Whether a decoded `/hello` body identifies a project-init-capable broker.
function Broker.isBrokerHello(value: any): boolean
	return type(value) == "table" and value.broker == true and value.projectInit == true
end

-- Other local programs can occupy these ports. Never display a response
-- body or an arbitrary transport error in the plugin.
function Broker.connectionHint(failure: any): string?
	local code = if type(failure) == "table" then failure.statusCode else nil
	local message = if type(failure) == "table" then failure.message else failure
	local text = if not code and type(message) == "string" then string.lower(message) else ""
	if code == 429 or text:find("too many requests") or (text:find("exceed") and text:find("limit")) then
		return "Too many requests. Wait a moment, then refresh."
	end
	if
		text:find("permission")
		or text:find("blocked")
		or text:find("denied")
		or text:find("not allowed")
		or text:find("trust check")
		or text:find("private ip")
	then
		return "Studio blocked the connection. Check WSync’s permission to access localhost, then refresh."
	end
	return nil
end

export type Folder = { id: string, name: string, isDefault: boolean? }

local function validFolderId(id: unknown): boolean
	return type(id) == "string" and #id == 32 and string.find(id, "[^0-9a-f]") == nil
end

--- nil means a legacy desktop with one implicit destination. An advertised
--- but empty or malformed list must never fall back to a hidden default.
function Broker.folders(hello: { [string]: any }): { Folder }?
	if hello.folders == nil then
		return nil
	end

	local folders: { Folder } = {}
	if type(hello.folders) ~= "table" then
		return folders
	end

	local seen: { [string]: boolean } = {}
	for index, raw in ipairs(hello.folders) do
		if type(raw) ~= "table" then
			continue
		end
		local item = raw :: { [string]: unknown }
		local id, name = item.id, item.name
		if
			type(id) == "string"
			and validFolderId(id)
			and not seen[id]
			and type(name) == "string"
			and name:find("%S")
			and not name:find("%c")
		then
			seen[id] = true
			table.insert(folders, {
				id = id,
				name = name,
				isDefault = index == 1 and item.isDefault ~= false,
			})
		end
	end
	return folders
end

local function isCountingNumber(value: any): boolean
	return type(value) == "number" and value == value and value >= 0 and value < math.huge and value % 1 == 0
end

--- Shape the `POST /projects/init` body: the request id plus place metadata,
--- with empty or unknown fields omitted rather than sent blank. Returns nil
--- when the inputs cannot form a valid request (malformed request id or
--- ids) — the caller treats that as a programming error, not a wire error.
function Broker.shapeInitRequest(
	requestId: any,
	place: PlaceInfo,
	folderId: string?,
	existingOnly: boolean?
): { [string]: any }?
	if type(requestId) ~= "string" or #requestId < 16 or string.find(requestId, "[^0-9a-f]") ~= nil then
		return nil
	end

	if not isCountingNumber(place.gameId) or not isCountingNumber(place.placeId) then
		return nil
	end

	local body: { [string]: any } = {
		requestId = requestId,
		gameId = place.gameId,
		placeId = place.placeId,
	}

	if folderId ~= nil then
		if not validFolderId(folderId) or existingOnly then
			return nil
		end
		body.folderId = folderId
	elseif existingOnly then
		body.existingOnly = true
	end

	if type(place.gameName) == "string" and place.gameName ~= "" then
		body.gameName = place.gameName
	end

	if type(place.placeName) == "string" and place.placeName ~= "" then
		body.placeName = place.placeName
	end

	if
		(place.creatorType == "User" or place.creatorType == "Group")
		and isCountingNumber(place.creatorId)
		and (place.creatorId :: number) > 0
	then
		body.creatorType = place.creatorType
		body.creatorId = place.creatorId
	end

	return body
end

--- Parse a `/projects/init` response body. Returns the `{slug, status}` on
--- `{ok: true, slug, status}`, or nil plus a human-readable reason.
function Broker.parseInitResponse(value: any): (InitOk?, string?)
	if type(value) ~= "table" then
		return nil, "the broker answered with a malformed response"
	end

	if value.ok ~= true then
		local message = value.error

		if type(message) == "table" then
			message = message.message or message.code
		end

		return nil, if type(message) == "string" and message ~= "" then message else "the broker rejected the request"
	end

	if type(value.slug) ~= "string" or value.slug == "" then
		return nil, "the broker did not name the created project"
	end

	return {
		slug = value.slug :: string,
		status = if type(value.status) == "string" and value.status ~= "" then value.status else "created",
	},
		nil
end

return Broker
