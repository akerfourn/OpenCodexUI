import assert from "node:assert/strict";
import { appendFileSync } from "node:fs";
import { createServer } from "node:net";

const evidence = process.env.OPENCODEX_TEST_DEBUG_EVIDENCE;
let connectionCount = 0;
let delayedVariables;
let targetReady;
let sourcePath;

/** Records only scenario metadata while the actual adapter protocol runs over loopback. */
function record(fields) {
  if (evidence) appendFileSync(evidence, `${JSON.stringify(fields)}\n`);
}

/** Implements the root launcher and its required target socket for controlled DAP tests. */
const server = createServer((socket) => {
  const channel = ++connectionCount === 1 ? "root" : "target";
  let buffer = Buffer.alloc(0);
  let sequence = 0;
  let pendingLaunch;
  let requestedTarget;

  function send(message) {
    const body = Buffer.from(JSON.stringify({seq: ++sequence, ...message}));
    socket.write(`Content-Length: ${body.length}\r\n\r\n`);
    socket.write(body);
    return sequence;
  }

  function respond(request, body = {}) {
    send({type: "response", command: request.command, request_seq: request.seq, success: true, body});
  }

  function event(name, body = {}) { send({type: "event", event: name, body}); }

  /** Drives deterministic pauses, late frame results and independent disconnects. */
  function receive(message) {
    if (message.type === "response") {
      if (message.request_seq === requestedTarget) assert.equal(message.success, true);
      return;
    }
    const args = message.arguments ?? {};
    record({channel, command: message.command});
    switch (message.command) {
      case "initialize":
        assert.equal(args.supportsStartDebuggingRequest, true);
        assert.equal(args.supportsRunInTerminalRequest, false);
        return respond(message, {supportsConfigurationDoneRequest: true, supportsConditionalBreakpoints: true});
      case "launch":
      case "attach":
        pendingLaunch = message;
        if (channel === "root") {
          assert.equal(args.autoAttachChildProcesses, false);
          if (message.command === "launch") {
            assert.equal(args.console, "internalConsole");
            assert.equal(args.env.ELECTRON_RUN_AS_NODE, null);
          } else {
            assert.equal(args.address, "127.0.0.1");
          }
        } else {
          assert.equal(args.__pendingTargetId, "fixture-target");
        }
        event("initialized");
        return;
      case "setBreakpoints": {
        sourcePath = args.source.path;
        record({channel, command: "breakpoints", count: args.breakpoints.length});
        const breakpoints = args.breakpoints.map((item,index) => ({id:index+21,verified:channel==="root",line:item.line}));
        if (channel === "target") {
          for (const point of breakpoints) event("breakpoint",{reason:"changed",breakpoint:{...point,verified:true}});
        }
        return respond(message,{breakpoints});
      }
      case "configurationDone":
        respond(message);
        if (channel === "root") {
          targetReady = () => respond(pendingLaunch);
          requestedTarget = send({type:"request",command:"startDebugging",arguments:{
            request:pendingLaunch.command, configuration:{__pendingTargetId:"fixture-target"}}});
        } else {
          event("output",{category:"console",output:"Fixture debugger started\n"});
          event("stopped",{threadId:1,reason:"breakpoint"});
          respond(pendingLaunch);
          targetReady();
        }
        return;
      case "threads":
        assert.equal(channel,"target");
        return respond(message,{threads:[{id:1,name:"Main"}]});
      case "stackTrace":
        assert.equal(channel,"target");
        return respond(message,{stackFrames:[{id:3,name:"main",line:2,column:1,source:{path:sourcePath,sourceReference:9}}],totalFrames:1});
      case "scopes":
        return respond(message,{scopes:[{name:"Local",variablesReference:11,expensive:false}]});
      case "variables":
        assert.equal(args.count,100);
        if (args.start === 1) {
          delayedVariables = () => respond(message,{variables:[{name:"stale",value:"hidden",variablesReference:0}]});
          return;
        }
        return respond(message,{variables:[{name:"fixture",value:"42",variablesReference:0}]});
      case "evaluate":
        return respond(message,{result:"42",variablesReference:0});
      case "source":
        assert.equal(args.sourceReference,9);
        return respond(message,{content:"const fixture = 42;\n"});
      case "continue":
        event("continued",{threadId:1});
        event("stopped",{threadId:1,reason:"step"});
        delayedVariables?.();
        return respond(message,{allThreadsContinued:true});
      case "disconnect":
        record({channel,command:"disconnect-policy",terminate:args.terminateDebuggee});
        return respond(message);
      default:
        throw new Error(`Unexpected debugger fixture command: ${message.command}`);
    }
  }

  socket.on("error", () => socket.destroy());
  socket.on("data", (chunk) => {
    buffer = Buffer.concat([buffer,chunk]);
    let header = buffer.indexOf("\r\n\r\n");
    while (header !== -1) {
      const length = Number(buffer.subarray(0,header).toString().slice("Content-Length: ".length));
      const end = header + 4 + length;
      if (buffer.length < end) break;
      const message = JSON.parse(buffer.subarray(header+4,end));
      buffer = buffer.subarray(end);
      receive(message);
      header = buffer.indexOf("\r\n\r\n");
    }
  });
});

server.listen(0,"127.0.0.1",() => {
  const {port} = server.address();
  process.stdout.write(`Debug server listening at 127.0.0.1:${port}\n`);
});
