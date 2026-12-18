#!/usr/bin/env node
// Usage: node scripts/check-studio-mcp.mjs target/debug/wsync (macOS/Linux).
// Also runs as a fake StudioMCP child. Never opens or writes a real place.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdtempSync, readFileSync, writeFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { createInterface } from "node:readline";
import { fileURLToPath } from "node:url";

if (process.env.WSYNC_MCP_FIXTURE) {
  const scenario = process.env.WSYNC_MCP_FIXTURE;
  let requested = false;
  for await (const line of createInterface({ input: process.stdin })) {
    const { id, method, params } = JSON.parse(line);
    if (method === "notifications/initialized") continue;
    const send = result => console.log(JSON.stringify({ jsonrpc: "2.0", id, result }));
    if (method === "initialize") {
      assert.ok(params.capabilities.elicitation);
      send({ protocolVersion: params.protocolVersion, capabilities: { tools: {} } });
      continue;
    }
    assert.equal(method, "tools/call");
    const { name, arguments: args } = params;
    const text = value => send({content: [{type: "text", text: JSON.stringify(value)}]});
    if (name === "list_roblox_studios") {
      const row = {id:"one", placeId: requested && scenario === "switch" ? 99 : 12, universeId: 7,
        mode: scenario === "play" ? "Play" : "Edit", persistedToCloud: true};
      text({studios: scenario === "duplicate" ? [row, {...row,id:"two"}] : [row]});
    } else if (name === "get_permissions") {
      text({requests_enabled:true,experience:{permissions:["feature-permission:studio.plugin:apis","open-cloud:universe:write"]
        .map(key=>({key,allowed:requested && scenario !== "deny"}))}});
    } else if (name === "request_permission_change") {
      assert.equal(requested,false);
      assert.equal(args.changes.length,1);
      requested = true;
      if (scenario === "prompt") {
        console.log(JSON.stringify({jsonrpc:"2.0",id:100,method:"elicitation/create",params:{
          message:"Approve?",requestedSchema:{type:"object",properties:{}}}}));
      } else text({});
    } else if (name === "screen_capture") {
      assert.equal(args.datamodel_type,"Client");
      send({content:[{type:"image",data:"AQID",mimeType:"image/jpeg"}]});
    } else {
      assert.equal(args.studio_id,"one");
      text({name,args,requested});
    }
  }
} else {
  const cli = resolve(process.argv[2] ?? "target/debug/wsync");
  const dir = mkdtempSync(join(tmpdir(),"wsync-mcp-"));
  try {
    const run = (args, scenario="edit", error=null) => {
      const selector = scenario === "duplicate" ? ["--place-id","12"] : ["--studio-id","one"];
      const out = spawnSync(cli,["mcp",...selector,...args],{cwd:dir,encoding:"utf8",timeout:10000,
        env:{...process.env,WSYNC_STUDIO_MCP:fileURLToPath(import.meta.url),WSYNC_MCP_FIXTURE:scenario}});
      if (error) {
        assert.notEqual(out.status,0);
        assert.match(out.stderr,error);
        return;
      }
      assert.equal(out.status,0,out.stderr);
      return JSON.parse(out.stdout);
    };
    assert.equal(run(["play"]).args.is_start,true);
    assert.equal(run(["stop"],"play").args.is_start,false);
    assert.equal(run(["open","--id","123","--universe","7"]).args.place_id,123);
    assert.equal(run(["close"]).name,"close_place");
    assert.equal(run(["places"]).name,"list_place");
    assert.equal(run(["save"]).requested,true);
    run(["save"],"play",/Stop play/);
    run(["reload"],"deny",/Permission not granted/);
    run(["reload"],"switch",/Studio changed/);
    run(["--yes","reload"],"prompt",/Studio approval required/);
    const reload = run(["reload"]);
    assert.equal(reload.requested,true);
    assert.equal(reload.args.datamodel_type,"Edit");
    assert.match(reload.args.code,/local discard = false/);
    const discard = run(["reload","--discard-working-copy"]);
    assert.match(discard.args.code,/local discard = true/);
    for (const [code, loaded, expected] of [
      [reload.args.code,false,"debug"],[reload.args.code,true,"reload"],[discard.args.code,true,"discard"]
    ]) {
      const mock = `
local calls = {}
local svc = {
  FindFirstChild = function() return ${loaded ? "{}" : "nil"} end,
  DebugPluginAsync = function() table.insert(calls,"debug") end,
  ReloadPluginAsync = function() table.insert(calls,"reload") end,
  DiscardPluginAsync = function() table.insert(calls,"discard") end,
  GetLogHistory = function() return {} end,
}
local game = { GetEngineFeature = function() return true end, GetService = function() return svc end }
local DateTime = { now = function() return { UnixTimestampMillis=1000 } end }
local task = { wait=function() end }
local function run()
${code}
end
local result = run()
assert(result.plugin == "user_WSync.rbxm" and #calls == 1 and calls[1] == "${expected}")
`;
      writeFileSync(join(dir,"mock.luau"),mock);
      const test = spawnSync("luau",["mock.luau"],{cwd:dir,encoding:"utf8"});
      assert.equal(test.status,0,test.stderr || String(test.error));
    }
    writeFileSync(join(dir,"probe.luau"),"return 42");
    for (const model of ["Edit","Server","Client"]) {
      const result = run(["eval","--model",model.toLowerCase(),"probe.luau"],"play");
      assert.equal(result.args.datamodel_type,model);
      assert.equal(result.args.code,"return 42");
    }
    run(["capture","--model","client","image.jpg"],"play");
    assert.deepEqual([...readFileSync(join(dir,"image.jpg"))],[1,2,3]);
    run(["capture","--model","client","image.jpg"],"play",/already exists/);
    run(["capture","--model","server","other.jpg"],"play",/requires edit or client/);
    run(["state"],"duplicate",/Multiple matching Studios/);
    run(["--place-id","99","state"],"edit",/No matching Studio/);
    console.log("Studio MCP tests passed");
  } finally {
    rmSync(dir,{recursive:true,force:true});
  }
}
