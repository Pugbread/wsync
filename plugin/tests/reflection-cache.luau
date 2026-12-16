local db = Fakes.DomDatabase.Classes
local function property(access)
	return { Kind = { Canonical = {} }, Scriptability = access, DataType = { Value = "String" } }
end
db.Base = {
	Properties = {
		Text = property("ReadWrite"),
		Label = { Kind = { Alias = { AliasFor = "Text" } } },
		OnlyRead = property("Read"),
		Empty = property("ReadWrite"),
	},
	DefaultProperties = { Text = { String = "Base" } },
}
db.Child = {
	Superclass = "Base",
	Properties = { Flag = property("Custom") },
	DefaultProperties = {
		Text = { String = "Child" },
		Flag = { String = "value" },
		Empty = {},
		OnlyRead = { String = "ignore" },
		Missing = { String = "ignore" },
	},
}
local Dom = require(ref("RealDom"))
local defaults = Dom.getDefaultProperties("Child")
assert(defaults == Dom.getDefaultProperties("Child") and table.isfrozen(defaults))
assert(defaults.Text.String == "Child" and defaults.Flag.String == "value")
assert(defaults.Empty == nil and defaults.OnlyRead == nil and defaults.Missing == nil)
assert(Dom.getDefaultProperties("Base").Text.String == "Base")
assert(next(Dom.getDefaultProperties("Unknown")) == nil)
local alias = Dom.findCanonicalPropertyDescriptor("Child", "Label")
assert(alias.className == "Base" and alias.name == "Text")
assert(Dom.findCanonicalPropertyDescriptor("Child", "Label") == alias and table.isfrozen(alias))
assert(Dom.findCanonicalPropertyDescriptor("Child", "Ghost") == nil)
local a = { ClassName = "Child", Text = "a" }
local b = { ClassName = "Child", Text = "b" }
local _, fromA = Dom.readProperty(a, "Label")
local _, fromB = Dom.readProperty(b, "Label")
assert(fromA == "a" and fromB == "b")
assert(Dom.writeProperty(b, "Label", "new"))
local ok, changed = Dom.readProperty(b, "Text")
assert(ok and changed == "new" and a.Text == "a")
