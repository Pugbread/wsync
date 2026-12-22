-- Module loader for the syncback scenarios. scripts/check-plugin-syncback.mjs
-- emits `SOURCES` (module name → plugin source text), `FAKES_SOURCE` and
-- `SCENARIO_SOURCE` ahead of this text, then runs the whole thing with the
-- standalone `luau` binary.
--
-- Every plugin module runs as a loadstring chunk that receives its own
-- `script` and `require`, so the Instance-shaped require arguments the
-- sources use (`WSync.Types`, `script.Parent.Parent.Snapshot`) resolve
-- through module refs instead of a DataModel. Modules the fakes stand in for
-- (Log, Config, Dom, Signal, Types) come from STUBS; everything else is the
-- real source. The real Log is still loadable as `RealLog`, for scenarios
-- about log formatting itself.

local Fakes = assert(loadstring(FAKES_SOURCE, "=fakes"))()

local function ref(name: string)
	return { __module = name }
end

local WSync = {
	Types = ref("Types"),
	Log = ref("Log"),
	Config = ref("Config"),
	Broker = ref("Broker"),
	SyncScope = ref("SyncScope"),
	Util = ref("Util"),
	Lib = {
		Dom = { __module = "Dom", SourceWrites = ref("SourceWrites") },
		Base64 = ref("Base64"),
		MsgPack = ref("MsgPack"),
		Sha256 = ref("Sha256"),
	},
	Remote = {
		__module = "Remote",
		Paths = ref("Paths"),
		BufferHash = ref("BufferHash"),
		SourceHash = ref("SourceHash"),
		SourceCache = ref("SourceCache"),
		Error = ref("RemoteError"),
	},
	Helpers = { equals = ref("equals"), generateRef = ref("generateRef") },
	Place = ref("SocketPlace"),
	Packages = { Signal = ref("Signal"), Promise = ref("Promise") },
}

local core = {
	Tree = ref("Tree"),
	Changes = ref("Changes"),
	Meta = ref("Meta"),
	Snapshot = ref("Snapshot"),
	Error = ref("Error"),
}

local function scriptFor(parent)
	return {
		Parent = parent,
		FindFirstAncestor = function(_, name)
			assert(name == "WSync", `unexpected ancestor lookup {name}`)
			return WSync
		end,
	}
end

-- Core/Processor is a module with children: `script.Read` / `script.Write`
-- from its own init, `script.Parent.Read` from theirs
local processor = scriptFor(core)
processor.Read = ref("Read")
processor.Write = ref("Write")

-- Reflection tests use the real descriptor wrappers with a tiny database.
Fakes.DomDatabase = { Classes = {} }
local realDom = {
	database = ref("DomDatabase"),
	Error = ref("DomError"),
	PropertyDescriptor = ref("DomDescriptor"),
	customProperties = ref("DomCustom"),
	EncodedValue = ref("DomEncoded"),
}

local divergence = scriptFor({ Processor = processor, Meta = core.Meta })
divergence.Protocol = ref("DivergenceProtocol")

local discovery = scriptFor(WSync)
discovery.Policy = ref("DiscoveryPolicy")
local transport = scriptFor(WSync)
transport.__module = "Transport"
transport.Hex = ref("Hex")
transport.Inbox = ref("Inbox")
transport.Error = ref("TransportError")
transport.Http = ref("Http")
transport.WebSocket = ref("WebSocket")
transport.LongPoll = ref("LongPoll")
WSync.Transport = transport

local SCRIPTS = {
	Discovery = discovery,
	Transport = transport,
	Http = scriptFor(transport),
	LongPoll = scriptFor(transport),
	Divergence = divergence,
	RealDom = realDom,
	DomDescriptor = scriptFor(realDom),
	WebSocket = scriptFor(WSync.Transport),
	Bulk = scriptFor({ Parent = WSync.Remote }),
	SyncOps = scriptFor({ Parent = WSync.Remote, Bulk = ref("Bulk") }),
	Paths = scriptFor(WSync.Remote),
	Read = scriptFor(processor),
	Write = scriptFor(processor),
	Processor = processor,
	Snapshot = scriptFor(core),
}

Fakes.Promise = {}
local STUBS = {
	Remote = { onTransportDisconnect = function() end },
	SocketPlace = { Name = "Scratch" },
	Promise = Fakes.Promise,
	Types = {},
	Log = Fakes.Log,
	Config = Fakes.Config,
	Dom = Fakes.Dom,
	DomDatabase = Fakes.DomDatabase,
	DomCustom = {},
	DomEncoded = Fakes.Dom.EncodedValue,
	Signal = Fakes.Signal,
}

local loaded = {}

local function require(moduleRef)
	local name = assert(type(moduleRef) == "table" and moduleRef.__module, "require expects a module ref")

	if loaded[name] == nil then
		if STUBS[name] ~= nil then
			loaded[name] = STUBS[name]
		else
			local source = assert(SOURCES[name], `no source for module {name}`)
			-- The prepended line turns the module's hot comments (`--!strict`)
			-- into plain comments; the modules are type-checked elsewhere
			local chunk = assert(loadstring("local script, require = ...\n" .. source, "=" .. name))
			local result = chunk(SCRIPTS[name] or scriptFor(nil), require)

			loaded[name] = if result == nil then false else result
		end
	end

	return loaded[name]
end

-- `game` and `workspace` must exist before any module loads (Read and
-- Watcher resolve their services at load time); a scenario installs a fresh
-- DataModel for itself
Fakes.installGlobals()

local scenario = assert(loadstring("local Fakes, ref, require = ...\n" .. SCENARIO_SOURCE, "=scenario"))
scenario(Fakes, ref, require)
