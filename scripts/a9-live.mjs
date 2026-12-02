import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { randomBytes, createHash } from "node:crypto";
import { once } from "node:events";
import { existsSync, mkdirSync, readFileSync, writeFileSync, unlinkSync, statSync, openSync, closeSync, fsyncSync } from "node:fs";
import { createRequire } from "node:module";
import { createServer } from "node:net";
import { DatabaseSync } from "node:sqlite";
import { resolve, join } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import {restoreDefaultUpdates} from "./a9-filter-restore.mjs";

// Separate from every M0/M1 allowance. Never recreate this directory to retry a paid task.
const workspace=resolve(import.meta.dirname,"../..");
const root=join(workspace,"target/a9-live");
const binary=join(workspace,"AutoCal/target/debug/autocal");
const node="/Users/example/.nvm/versions/node/v22.14.0/bin/node";
const executable="/Users/example/.opencode/bin/opencode";
const botEntry=join(workspace,"opencode-telegram-bot-m0/dist/autocal/start.js");
const plist="/Users/example/Library/LaunchAgents/com.grinev.opencode-telegram-bot.plist";
const label="gui/501/com.grinev.opencode-telegram-bot";
const modelID="deepseek/deepseek-v4.1-flash-1017";
const model=`openrouter/${modelID}`;
const project=join(root,"project"), runtime=join(root,"runtime"), allowance=join(root,"allowance");
const configPath=join(root,"service.json"), botPath=join(root,"bot.json");
const sha=(text)=>createHash("sha256").update(text).digest("hex");
const check=(condition,name)=>{if(!condition)throw new Error(name);};
process.umask(0o077);
assert.equal(process.getuid(),501);
assert.ok(["--prepare-approved","--execute-approved","--continue-human-approved","--regress-human-approved"].includes(process.argv[2])&&process.argv.length===3);
const regressing=process.argv[2]==="--regress-human-approved";
const continuing=regressing||process.argv[2]==="--continue-human-approved";
let roleDirectory=allowance;
function command(program,args,options={}) {
  const result=spawnSync(program,args,{encoding:"utf8",timeout:20_000,...options});
  check(!result.error,"command could not execute");return result;
}
function durable(path,value,exclusive=false) {
  const fd=openSync(path,exclusive?"wx":"w",0o600);
  try {writeFileSync(fd,JSON.stringify(value,null,2)+"\n");fsyncSync(fd);}finally{closeSync(fd);}
  const directory=openSync(resolve(path,".."),"r");try{fsyncSync(directory);}finally{closeSync(directory);}
}
const instructionSummary="A9 synthetic invoice rounding";
const instructionText="This is an explicitly authorized synthetic AutoCal acceptance task, not production work. Implement total_cents(unit_cents, quantity, discount_percent=0) in invoice.py. Inputs are integers. Reject negative price or quantity, and discounts outside 0..100 with ValueError. Return the nonnegative integer-cent total after discount, rounding half-cent ties upward. Zero quantity returns zero. Read invoice.py and test_invoice.py; edit only invoice.py. Do not edit tests, use shell/network/subagents, commit, or create background work. AutoCal independently runs the registered InvoiceTotalTests verification after your response. Do not create screenshots for this text-only acceptance.";

if(process.argv[2]==="--prepare-approved") {
  check(!existsSync(root),"A9 directory already exists; preserve allowance and investigate, never reset");
  for(const path of ["","allowance","backup","project","runtime","runtime/config","runtime/config/opencode","bot-state","bot-home","bot-home/config","bot-home/data","bot-home/cache","bot-home/state","bot-home/tmp"]) {
    mkdirSync(join(root,path),{mode:0o700});
  }
  const nonce=randomBytes(16).toString("hex");
  const event_ids=[`a9${nonce}0`,`a9${nonce}1`];
  const text=`A9续聊 ${nonce}：刚才运行了哪项测试？请根据当前原会话指出完整测试名称、用例数量及结果。只回答，不调用工具，不重新运行或修改文件。`;
  const google=JSON.parse(readFileSync(join(workspace,"AutoCal/target/google-acceptance/config.json")));
  const permit={protocol:"autocal-a9-bounded-v1",additional_tasks:2,maximum_new_events:2,
    roles:["automatic","human-continuation"],model,nonce,event_ids,execution_event:event_ids[0],project:"demo",
    calendar_id:google.calendar_id,project_directory:project,instruction_sha256:sha(`${instructionSummary}\n${instructionText}`),
    human_prompt_sha256:sha(text),expires_at_ms:Date.now()+7_200_000,authorization:"User explicitly approved bounded A9; no sleep, Intel hardware or production deployment."};
  durable(join(allowance,"approval.json"),permit,true);
  durable(join(root,"followup.json"),{text},true);
  const require=createRequire(join(workspace,"opencode-telegram-bot-m0/package.json"));
  const keys=["TELEGRAM_BOT_TOKEN","TELEGRAM_ALLOWED_USER_ID","OPENCODE_API_URL","OPENCODE_SERVER_USERNAME","OPENCODE_SERVER_PASSWORD"];
  const selected=readFileSync("/Users/example/Library/Application Support/opencode-telegram-bot/.env","utf8")
    .split(/\r?\n/).filter(line=>keys.some(key=>new RegExp(`^\\s*(?:export\\s+)?${key}\\s*=`).test(line))).join("\n");
  const source=require("dotenv").parse(selected);
  check(keys.filter(key=>key!=="OPENCODE_SERVER_USERNAME").every(key=>!!source[key]),"required authorized Bot fields missing");
  durable(join(root,"authorized-fields.json"),source,true);
  writeFileSync(join(root,"telegram-token"),source.TELEGRAM_BOT_TOKEN,{mode:0o600,flag:"wx"});
  const installed=JSON.parse(readFileSync("/Users/example/.config/opencode/opencode.json"));
  const auth=JSON.parse(readFileSync("/Users/example/.local/share/opencode/auth.json")).openrouter;
  const provider=installed.provider?.openrouter;
  check(auth?.type==="api"&&!!auth.key,"selected provider credential unavailable");
  check(!provider?.npm||provider.npm==="@openrouter/ai-sdk-provider","custom provider adapter blocked");
  check(!provider?.options?.baseURL||provider.options.baseURL==="https://openrouter.ai/api/v1","custom provider origin blocked");
  durable(join(runtime,"config/opencode/opencode.json"),{
    model,small_model:model,enabled_providers:["openrouter"],
    provider:{openrouter:{options:{apiKey:auth.key},models:{[modelID]:{name:modelID,limit:{context:1048576,output:4096}}}}},
    permissions:[{action:"*",resource:"*",effect:"deny"}],
  },true);
  writeFileSync(join(project,"invoice.py"),'def total_cents(unit_cents, quantity, discount_percent=0):\n    raise NotImplementedError("Synthetic acceptance: implementation intentionally absent")\n',{mode:0o600,flag:"wx"});
  writeFileSync(join(project,"test_invoice.py"),`import unittest\nfrom invoice import total_cents\n\nclass InvoiceTotalTests(unittest.TestCase):\n    def test_normal_and_default_discount(self):\n        self.assertEqual(total_cents(1250, 3, 10), 3375)\n        self.assertEqual(total_cents(199, 2), 398)\n    def test_half_up_and_zero(self):\n        self.assertEqual(total_cents(101, 1, 50), 51)\n        self.assertEqual(total_cents(1, 1, 50), 1)\n        self.assertEqual(total_cents(100, 0, 10), 0)\n        self.assertEqual(total_cents(100, 5, 100), 0)\n    def test_invalid_ranges(self):\n        for args in [(-1, 1, 0), (1, -1, 0), (1, 1, -1), (1, 1, 101)]:\n            with self.subTest(args=args):\n                with self.assertRaises(ValueError):\n                    total_cents(*args)\n`,{mode:0o600,flag:"wx"});
  for(const args of [["init","--quiet"],["add","invoice.py","test_invoice.py"],["-c","user.name=A9 Fixture","-c","user.email=fixture@example.invalid","-c","core.hooksPath=/dev/null","commit","--quiet","-m","Synthetic failing acceptance baseline"]]) {
    check(command("/usr/bin/git",["-C",project,...args]).status===0,"synthetic fixture baseline failed");
  }
  const baseline=command("/usr/bin/python3",["-B","-m","unittest","-v","test_invoice.InvoiceTotalTests"],{cwd:project});
  check(baseline.status!==0&&baseline.stderr.includes("Ran 3 tests"),"verification must fail against the untouched fixture");
  const config={
    execution_mode:"trusted-account",calendar_id:google.calendar_id,claimant:"a9-bounded",
    state_directory:join(root,"gate"),allowed_writers:google.allowed_writers,oauth:google.oauth,
    acceptance_window:{approval_directory:allowance,nonce,event_ids,execution_event:event_ids[0],project:"demo"},
    service:{listen:"127.0.0.1:48981",token:randomBytes(32).toString("hex"),scan_seconds:2,retention_days:30,
      telegram:{token_file:join(root,"telegram-token"),recipient:String(source.TELEGRAM_ALLOWED_USER_ID)}},
    projects:{demo:{directory:project,verification_version:"a9-invoice-three-cases-v1",
      covered_instructions:[`${instructionSummary}\n${instructionText}`],
      verification:[{program:"/usr/bin/python3",args:["-B","-m","unittest","-v","test_invoice.InvoiceTotalTests"],directory:project,expected_exit:0,artifacts:[]}],
      executor:{url:"http://127.0.0.1:48982",password:randomBytes(32).toString("hex"),
        model:{providerID:"openrouter",id:modelID},
        permissions:[{action:"*",resource:"*",effect:"deny"},...["invoice.py","test_invoice.py"].map(resource=>({action:"read",resource,effect:"allow"})),{action:"edit",resource:"invoice.py",effect:"allow"}],
        supervisor:{executable,runtime_directory:runtime,mcp_servers:[]}}}},
  };
  durable(configPath,config,true);
  writeFileSync(join(root,"backup/bot.plist"),readFileSync(plist),{mode:0o600,flag:"wx"});
  durable(join(root,"result.json"),{result:"PREPARED_NO_LIVE_SUBMISSIONS",model,events:0,model_tasks:0,baseline_tests:3,baseline_failed:true,
    verification_file_sha256:sha(readFileSync(join(project,"test_invoice.py"))),created_at:new Date().toISOString()},true);
  console.log("Prepared private, separately budgeted A9. No events, inference, Telegram requests or service changes.");
  process.exit(0);
}

if(continuing) {
  const prior=JSON.parse(readFileSync(join(root,"result.json")));
  const approved=JSON.parse(readFileSync(join(allowance,"approval.json")));
  const automatic=JSON.parse(readFileSync(join(allowance,"automatic.json")));
  check(prior.rollback_verified&&prior.owned_resources_stopped&&prior.events===2&&prior.model_tasks===(regressing?2:1),"previous bounded window not safely closed");
  if(regressing)check(!prior.regression_allowance_directory,"single new regression grant already created; never reset");
  else check(!existsSync(join(allowance,"human.json"))&&!existsSync(join(allowance,"human-dispatched.json")),"human role already reserved; never retry");
  check(automatic.session_id===prior.session_id&&automatic.run_id===prior.automatic_result.run_id&&(regressing||Date.now()<approved.expires_at_ms),"original session or live allowance unavailable");
  const attempt=randomBytes(4).toString("hex");
  mkdirSync(join(root,"attempts"),{mode:0o700,recursive:true});
  const attemptDirectory=join(root,"attempts",attempt);
  mkdirSync(attemptDirectory,{mode:0o700});
  durable(join(attemptDirectory,"prior-result.json"),prior,true);
  durable(join(attemptDirectory,"prior-approval.json"),approved,true);
  if(regressing) {
    roleDirectory=join(root,`regression-${attempt}`);mkdirSync(roleDirectory,{mode:0o700});
    const nonce=randomBytes(16).toString("hex");
    const renewedText=`A9回归 ${nonce}：刚才实际运行了哪项测试？请根据当前原会话及 AutoCal 的已验证交接事实，说明测试名称、用例数量、实际结果，以及由谁执行。只回答，不调用工具，不重跑或修改文件。`;
    const original_sha256={};
    for(const name of ["approval.json","automatic.json","human.json","human-dispatched.json"])original_sha256[name]=sha(readFileSync(join(allowance,name)));
    durable(join(roleDirectory,"approval.json"),{protocol:"autocal-a9-regression-v1",additional_tasks:1,maximum_new_events:0,
      roles:["human-context-regression"],model,nonce,original_nonce:approved.nonce,project:"demo",
      session_id:prior.session_id,run_id:automatic.run_id,execution_event:approved.execution_event,
      original_allowance_directory:allowance,original_sha256,prompt_sha256:sha(renewedText),expires_at_ms:Date.now()+1_800_000},true);
    writeFileSync(join(roleDirectory,"original-automatic.json"),readFileSync(join(allowance,"automatic.json")),{mode:0o600,flag:"wx"});
    durable(join(roleDirectory,"followup.json"),{text:renewedText},true);
    prior.regression_allowance_directory=roleDirectory;prior.regression_tasks=0;
  }else {
    const renewedText=`A9续聊 ${approved.nonce}-${attempt}：刚才运行了哪项测试？请根据当前原会话指出完整测试名称、用例数量及结果。只回答，不调用工具，不重新运行或修改文件。`;
    approved.human_prompt_sha256=sha(renewedText);
    durable(join(allowance,"approval.json"),approved);
    durable(join(root,"followup.json"),{text:renewedText});
  }
  prior.continuation_attempt=attempt;
  const require=createRequire(join(workspace,"opencode-telegram-bot-m0/package.json"));
  const keys=["TELEGRAM_BOT_TOKEN","TELEGRAM_ALLOWED_USER_ID","OPENCODE_API_URL","OPENCODE_SERVER_USERNAME","OPENCODE_SERVER_PASSWORD"];
  const selected=readFileSync("/Users/example/Library/Application Support/opencode-telegram-bot/.env","utf8")
    .split(/\r?\n/).filter(line=>keys.some(key=>new RegExp(`^\\s*(?:export\\s+)?${key}\\s*=`).test(line))).join("\n");
  const fields=require("dotenv").parse(selected);
  check(keys.filter(key=>key!=="OPENCODE_SERVER_USERNAME").every(key=>!!fields[key]),"authorized Bot fields missing");
  durable(join(root,"authorized-fields.json"),fields,true);
  const installed=JSON.parse(readFileSync("/Users/example/.config/opencode/opencode.json"));
  const auth=JSON.parse(readFileSync("/Users/example/.local/share/opencode/auth.json")).openrouter;
  const provider=installed.provider?.openrouter;
  check(auth?.type==="api"&&!!auth.key,"selected provider credential unavailable");
  check(!provider?.npm||provider.npm==="@openrouter/ai-sdk-provider","custom provider adapter blocked");
  check(!provider?.options?.baseURL||provider.options.baseURL==="https://openrouter.ai/api/v1","custom provider origin blocked");
  durable(join(runtime,"config/opencode/opencode.json"),{model,small_model:model,enabled_providers:["openrouter"],
    provider:{openrouter:{options:{apiKey:auth.key},models:{[modelID]:{name:modelID,limit:{context:1048576,output:4096}}}}},
    permissions:[{action:"*",resource:"*",effect:"deny"}]},true);
  const google=JSON.parse(readFileSync(join(workspace,"AutoCal/target/google-acceptance/config.json")));
  durable(configPath,{execution_mode:"trusted-account",calendar_id:approved.calendar_id,claimant:"a9-bounded",
    state_directory:join(root,"gate"),allowed_writers:google.allowed_writers,oauth:google.oauth,
    acceptance_window:{approval_directory:allowance,nonce:approved.nonce,event_ids:approved.event_ids,execution_event:approved.execution_event,project:"demo"},
    ...(regressing?{handoff_regression:{approval_directory:roleDirectory}}:{}),
    service:{manual_only:true,listen:"127.0.0.1:48981",token:randomBytes(32).toString("hex"),scan_seconds:2,retention_days:30,telegram:null},
    projects:{demo:{directory:project,verification_version:"a9-invoice-three-cases-v1",covered_instructions:[`${instructionSummary}\n${instructionText}`],
      verification:[{program:"/usr/bin/python3",args:["-B","-m","unittest","-v","test_invoice.InvoiceTotalTests"],directory:project,expected_exit:0,artifacts:[]}],
      executor:{url:"http://127.0.0.1:48982",password:randomBytes(32).toString("hex"),model:{providerID:"openrouter",id:modelID},
        permissions:[{action:"*",resource:"*",effect:"deny"}],supervisor:{executable,runtime_directory:runtime,mcp_servers:[]}}}}},true);
  prior.result="PREPARED_HUMAN_CONTINUATION_ONLY";
  prior.user_confirmed_normal_status_before_continuation=true;
  prior.previous_window_failure={step:prior.failed_step,failure:prior.failure};
  delete prior.failed_step;delete prior.failure;
  prior.rollback_verified=false;prior.owned_resources_stopped=false;prior.staged_credentials_removed=false;
  durable(join(root,"result.json"),prior);
}
const source=JSON.parse(readFileSync(join(root,"authorized-fields.json")));
const config=JSON.parse(readFileSync(configPath));
const approval=JSON.parse(readFileSync(join(allowance,"approval.json")));
const state=JSON.parse(readFileSync(join(root,"result.json")));
check(state.result===(continuing?"PREPARED_HUMAN_CONTINUATION_ONLY":"PREPARED_NO_LIVE_SUBMISSIONS"),"A9 execution is one-shot; inspect existing receipts, do not replay");
const text=JSON.parse(readFileSync(join(regressing?roleDirectory:root,"followup.json"))).text;
const humanNonce=regressing?JSON.parse(readFileSync(join(roleDirectory,"approval.json"))).nonce:approval.nonce;
const humanDispatch=join(roleDirectory,regressing?"dispatched.json":"human-dispatched.json");
let coordinator,poller,session,rollbackTimer,rollbackPromise,bootedOut=false,switchedAt,botOutput="",interrupted=false;
let step="preflight";
const save=()=>durable(join(root,"result.json"),state);
const alive=child=>child&&child.exitCode===null&&child.signalCode===null;
function originalJob() {
  const result=command("/bin/launchctl",["print",label]);
  return result.status===0?Number(result.stdout.match(/^\s*pid = (\d+)$/m)?.[1]):null;
}
function processExists(pid){try{process.kill(pid,0);return true;}catch(error){if(error.code==="ESRCH")return false;throw error;}}
function processIdentity(pid) {
  const result=command("/bin/ps",["-p",String(pid),"-o","pid=,lstart=,comm="]);
  check(result.status===0,"process identity unavailable");return result.stdout.trim();
}
async function telegram(method,body) {
  const response=await fetch(`https://api.telegram.org/bot${source.TELEGRAM_BOT_TOKEN}/${method}`,{
    method:"POST",headers:{"content-type":"application/json"},body:JSON.stringify(body),redirect:"error",signal:AbortSignal.timeout(10_000)});
  const value=await response.json();check(response.ok&&value.ok,`Telegram ${method} failed`);return value.result;
}
async function send(message,copy=false) {
  const result=await telegram("sendMessage",{chat_id:Number(source.TELEGRAM_ALLOWED_USER_ID),text:message,
    ...(copy&&Array.from(message).length<=256?{reply_markup:{inline_keyboard:[[{text:"复制完整测试文本",copy_text:{text:message}}]]}}:{})});
  (state.operational_message_ids??=[]).push(result.message_id);save();return result;
}
async function backend() {
  const base=new URL(source.OPENCODE_API_URL);
  check(["localhost","127.0.0.1","[::1]"].includes(base.hostname),"original backend must be local");
  const values=[];
  for(const route of ["/api/info","/api/session/active"]) {
    const response=await fetch(new URL(route,base),{headers:{authorization:`Basic ${Buffer.from(`${source.OPENCODE_SERVER_USERNAME||"opencode"}:${source.OPENCODE_SERVER_PASSWORD}`).toString("base64")}`},redirect:"error",signal:AbortSignal.timeout(5000)});
    check(response.ok,"original backend health failed");values.push(await response.json());
  }
  check(values[0].version==="2.4.3","original backend version changed");
  check(Object.keys(values[1].data??values[1]).length===0,"original backend busy; switch not permitted");
  return {pid:values[0].pid,version:values[0].version};
}
async function request(route,{direct=false,...options}={}) {
  return fetch(`http://127.0.0.1:${direct?48982:48981}${route}`,{...options,redirect:"error",signal:AbortSignal.timeout(20_000),
    headers:{"content-type":"application/json","x-autocal-project":"demo",authorization:direct?`Basic ${Buffer.from(`opencode:${config.projects.demo.executor.password}`).toString("base64")}`:`Bearer ${config.service.token}`}});
}
async function json(route,options) {const response=await request(route,options);check(response.ok,`owned API failed HTTP ${response.status}`);return response.json();}
async function until(test,ms,description) {
  const deadline=Date.now()+ms;while(Date.now()<deadline){if(await test())return;await sleep(200);}throw new Error(description);
}
function query(sql) {
  const db=new DatabaseSync(join(config.state_directory,"gate.sqlite"),{readOnly:true});
  try{return db.prepare(sql).all();}finally{db.close();}
}
function immutableAutomaticEvidence() {
  return sha(JSON.stringify({
    runs:query("SELECT * FROM scheduled_runs ORDER BY run_id"),
    outboxes:query("SELECT * FROM delivery_outbox ORDER BY run_id,channel,part"),
    events:query("SELECT * FROM event_instances ORDER BY event_id"),
    instruction_file:sha(readFileSync(join(project,"invoice.py"))),
    verification_file:sha(readFileSync(join(project,"test_invoice.py"))),
    automatic_intent:sha(readFileSync(join(allowance,"automatic.json"))),
  }));
}
const botEnvironment={PATH:"/usr/bin:/bin",HOME:join(root,"bot-home"),OPENCODE_TELEGRAM_HOME:join(root,"bot-home"),
  XDG_CONFIG_HOME:join(root,"bot-home/config"),XDG_DATA_HOME:join(root,"bot-home/data"),XDG_CACHE_HOME:join(root,"bot-home/cache"),
  XDG_STATE_HOME:join(root,"bot-home/state"),TMPDIR:join(root,"bot-home/tmp"),LOG_LEVEL:"info"};
async function startService() {
  check(!interrupted,"acceptance window ended; no new owned service startup");
  coordinator=spawn(binary,["serve",configPath],{cwd:root,env:botEnvironment,stdio:"ignore"});
  await once(coordinator,"spawn");
  await until(async()=>{check(alive(coordinator),"service exited before readiness");
    try {const response=await request("/autocal/readiness");return response.ok&&(await response.json()).ready;}catch(error){if(error.cause?.code==="ECONNREFUSED")return false;throw error;}
  },30_000,"service readiness deadline");
}
async function stopChild(child,ms) {
  if(!alive(child))return;
  child.kill("SIGTERM");await until(()=>!alive(child),ms,"owned process did not exit; preserve evidence");
}
function journalStopped() {
  const rows=query("SELECT generation,phase,pid,identities,quiescent,evidence FROM supervisor_generations");
  check(rows.length>0&&rows.every(row=>row.phase==="STOPPED"&&row.quiescent===1),"durable stop evidence absent");
  const processes=command("/bin/ps",["-axo","pid=,pgid="]).stdout.trim().split("\n").map(line=>line.trim().split(/\s+/).map(Number));
  for(const row of rows) {
    const known=JSON.parse(row.identities),evidence=JSON.parse(row.evidence);
    check(processes.every(([pid,group])=>!Object.hasOwn(known,pid)&&group!==row.pid),"owned process or group survived");
    check(evidence.child_reaped&&evidence.owned_group_absent&&evidence.observed_descendants_absent,"stop evidence mismatch");
  }
  check(query("SELECT count(*) n FROM repository_leases")[0].n===0,"lease remains");
  return rows.map(({generation,phase,pid,evidence})=>({generation,phase,pid,evidence:JSON.parse(evidence)}));
}
async function stopService() {
  await stopChild(coordinator,30_000);check(coordinator.exitCode===0,"service shutdown failed");
  state.stop_evidence=journalStopped();
}
async function google(method,path,body,etag) {
  const token=JSON.parse(readFileSync(config.oauth.token_file)).access_token;
  const response=await fetch(`https://www.googleapis.com/calendar/v3/calendars/${encodeURIComponent(config.calendar_id)}/events${path}`,{
    method,headers:{authorization:`Bearer ${token}`,"content-type":"application/json",...(etag?{"if-match":etag}:{})},
    ...(body?{body:JSON.stringify(body)}:{}),redirect:"error",signal:AbortSignal.timeout(15_000)});
  check(response.ok,`Calendar request failed HTTP ${response.status}; no write retry`);
  return response.json();
}
async function rollback() {
  if(rollbackPromise)return rollbackPromise;
  rollbackPromise=(async()=>{
    clearTimeout(rollbackTimer);state.rollback_started_at=new Date().toISOString();save();
    await stopChild(poller,20_000);
    check(!poller||!processExists(poller.pid),"test poller still present");
    check(!existsSync(join(root,"bot-state/polling.lock")),"polling lock retained");
    state.test_poller_exited=true;
    try { if(bootedOut) {
      check(readFileSync(plist).equals(readFileSync(join(root,"backup/bot.plist"))),"installed plist changed");
      check(originalJob()===null,"unexpected original job already loaded");
      state.polling_filter_restoration=await restoreDefaultUpdates(telegram,{
        originalStopped:originalJob()===null&&!processExists(state.original_bot_pid),
        testStopped:!alive(poller)&&(!poller||!processExists(poller.pid)),
      });
      save();
      check(command("/bin/launchctl",["bootstrap","gui/501",plist]).status===0,"original job restore failed");
      await until(()=>Number.isSafeInteger(originalJob())&&originalJob()>1,15_000,"restored PID unavailable");
      state.restored_bot_pid=originalJob();
      await until(()=>processIdentity(state.restored_bot_pid).includes("node"),10_000,"restored program identity unexpected");
      state.original_backend_unchanged=JSON.stringify(await backend())===JSON.stringify(state.original_backend);
      check(state.original_backend_unchanged,"original backend identity changed");
      state.downtime_ms=Date.now()-switchedAt;
      state.restored_at=new Date().toISOString();
      state.rollback_verified=true;bootedOut=false;save();
      try{await send("有界 A9 临时测试窗口已结束，现用 Bot 已恢复。请现在发送 /status 确认现用 Bot 正常；不要重复测试任务文本。");}catch{state.restoration_notice_failed=true;}
    }} finally {
      if(coordinator)await stopService();
      state.owned_resources_stopped=!alive(poller)&&!alive(coordinator);
      save();
    }
  })();return rollbackPromise;
}
for(const signal of ["SIGINT","SIGTERM"])process.once(signal,()=>{
  interrupted=true;void rollback().catch(()=>{state.rollback_error="signal rollback unverified; preserve credentials and state";save();});
});

try {
  state.result="RUNNING";state.started_at=new Date().toISOString();save();
  check((continuing||!existsSync(join(allowance,"automatic.json")))&&!existsSync(join(roleDirectory,"human.json")),"role already reserved");
  state.original_bot_pid=originalJob();check(state.original_bot_pid>1,"original Bot not running");
  const originalIdentity=processIdentity(state.original_bot_pid);
  check(originalIdentity.includes("node"),"original Bot identity unexpected");
  state.original_backend=await backend();
  const identity=await telegram("getMe",{});check(identity.is_bot,"Telegram identity mismatch");
  check(!(await telegram("getWebhookInfo",{})).url,"existing webhook blocks switch");
  state.bot_identity={id:identity.id,username:identity.username};
  state.original_plist={sha256:sha(readFileSync(plist)),uid:statSync(plist).uid,mode:statSync(plist).mode&0o777};
  for(const port of [48981,48982]){const server=createServer().listen(port,"127.0.0.1");await once(server,"listening");await new Promise(resolve=>server.close(resolve));}
  if(continuing)state.automatic_evidence_before_human=immutableAutomaticEvidence();
  else check(command(binary,["auth","refresh",configPath],{env:botEnvironment}).status===0,"independent Google refresh failed");
  await startService();
  let automatic=state.automatic_result;
  if(!continuing) {
  await send("开始已批准的有界 A9：仅新建两条明确测试日历事件，最多一个自动任务加一次原会话续聊。现用 Bot 尚未切换。收到自动报告后也请先不要使用其中的接管命令；稍后会另发唯一可复制的续聊指令。本次仅文字报告，不进行休眠或永久部署。");
  step="creating-two-events";
  const start=new Date(Date.now()+3000).toISOString(),end=new Date(Date.now()+63_000).toISOString();
  for(const [index,id] of approval.event_ids.entries()) {
    const event={id,summary:index===0?`[demo] ${instructionSummary}`:"[unregistered-a9] A9 explicitly synthetic preclaim rejection",
      description:index===0?instructionText:"Synthetic acceptance only. This intentionally unregistered alias must be rejected before session creation. Do not execute.",
      start:{dateTime:start,timeZone:"Asia/Tokyo"},end:{dateTime:end,timeZone:"Asia/Tokyo"},
      extendedProperties:{private:{"autocal.a9_nonce":approval.nonce}},reminders:{useDefault:false}};
    durable(join(allowance,`event-${index}.json`),{intent_at:new Date().toISOString(),id,nonce:approval.nonce,body_sha256:sha(JSON.stringify(event)),delivery:"unknown-until-readback"},true);
    const created=await google("POST","",event);check(created.id===id,"created event identity mismatch");
    const current=await google("GET",`/${id}`);check(current.extendedProperties.private["autocal.a9_nonce"]===approval.nonce,"event readback nonce mismatch");
    (state.event_ids??=[]).push(id);state.events=state.event_ids.length;save();
  }
  step="automatic-execution";
  console.log("Real A9 automatic Calendar service running; original Bot remains untouched.");
  await until(async()=>{
    check(alive(coordinator),"service exited");
    const rows=query("SELECT s.result FROM scheduled_runs s JOIN event_instances e ON e.run_id=s.run_id WHERE e.event_id='"+approval.execution_event+"' AND s.result IS NOT NULL");
    if(!rows.length)return false;
    automatic=JSON.parse(rows[0].result);return true;
  },240_000,"automatic result deadline; no additional task retry");
  state.automatic_result=automatic;state.model_tasks=existsSync(join(allowance,"automatic.json"))?1:0;save();
  check(automatic.status==="SUCCEEDED"&&automatic.stop_verified,"automatic task not verified SUCCEEDED; human slot cannot be reassigned");
  session=automatic.session_id;state.session_id=session;
  check(sha(readFileSync(join(project,"test_invoice.py")))===state.verification_file_sha256,"registered tests changed");
  const verification=command("/usr/bin/python3",["-B","-m","unittest","-v","test_invoice.InvoiceTotalTests"],{cwd:project});
  check(verification.status===0&&verification.stderr.includes("Ran 3 tests"),"independent three-case verification failed");
  state.verification={name:"test_invoice.InvoiceTotalTests",cases:3,exit:0};
  await until(()=>query("SELECT * FROM delivery_outbox WHERE phase NOT IN ('DELIVERED','NOT_CLAIMED')").length===0,30_000,"separate outboxes not completely delivered");
  state.deliveries=query("SELECT channel,part,phase,receipt FROM delivery_outbox");
  const terminal=await google("GET",`/${approval.execution_event}`);
  check(terminal.extendedProperties.private["autocal.state"]==="SUCCEEDED"&&terminal.description.startsWith(instructionText),"conditional Calendar terminal readback failed");
  state.calendar_terminal_readback=true;
  const rejected=query("SELECT phase,run_id FROM event_instances WHERE event_id='"+approval.event_ids[1]+"'");
  check(rejected.length===1&&rejected[0].phase==="REJECTED","preclaim rejection missing");
  check(query("SELECT * FROM scheduled_runs WHERE session IS NOT NULL").length===1,"unexpected automatic session");
  const rejectedReport=query("SELECT result FROM scheduled_runs WHERE result IS NOT NULL").map(row=>JSON.parse(row.result)).find(result=>result.status==="REJECTED");
  check(rejectedReport&&!rejectedReport.session_id,"rejection must explicitly have no session");
  state.rejected_no_session=true;
  await stopService();await startService();
  } else {
    session=state.session_id;
    check(immutableAutomaticEvidence()===state.automatic_evidence_before_human,"manual-only startup changed automatic records");
  }
  check((await json(`/api/session/${session}`)).data.id===session,"original session unavailable after restart");
  const before=(await json(`/api/session/${session}/message?order=desc&limit=100`,{direct:true})).data;
  check(before.some(item=>item.type==="shell"&&item.command?.includes("test_invoice.InvoiceTotalTests")&&item.exit===0),"controlled real shell test evidence missing");
  const automaticAssistants=before.filter(item=>item.type==="assistant");
  check(automaticAssistants.length>0&&automaticAssistants.every(item=>item.model?.providerID==="openrouter"&&item.model?.id===modelID&&Number.isFinite(item.time?.completed)),"actual automatic model identity/completion mismatch");
  const tools=automaticAssistants.flatMap(item=>item.content.filter(part=>part.type==="tool"));
  check(tools.some(tool=>tool.name==="read"&&tool.state.status==="completed")&&tools.some(tool=>["write","edit","patch"].includes(tool.name)&&tool.state.status==="completed"),"real automatic read/edit tool evidence missing");
  state.automatic_tools=tools.map(tool=>({id:tool.id,name:tool.name,status:tool.state.status}));
  state.history_before=before.map(item=>item.id);state.restart_history_preserved=true;save();
  state.previous_completion_run=(await json("/autocal/repository")).last_completed?.run_id;
  durable(join(root,"bot-state/selection.json"),{project:"demo",session});
  durable(botPath,{deploymentMode:"service",coordinatorUrl:"http://127.0.0.1:48981",coordinatorToken:config.service.token,
    projects:["demo"],locale:"zh",readOnly:false,botToken:source.TELEGRAM_BOT_TOKEN,
    allowedUserId:Number(source.TELEGRAM_ALLOWED_USER_ID),stateDirectory:join(root,"bot-state"),
    acceptancePermit:{project:"demo",session,text,approvalDirectory:roleDirectory}},true);
  check(command(node,[botEntry,"--preflight-only",botPath],{cwd:root,env:botEnvironment}).status===0,"bounded Bot preflight failed");
  check(!existsSync(join(roleDirectory,"human.json")),"preflight consumed human slot");
  step="bounded-bot-switch";
  check(!interrupted,"interrupted before switch");
  check(originalJob()===state.original_bot_pid&&processIdentity(state.original_bot_pid)===originalIdentity,"original Bot identity changed");
  check(JSON.stringify(await backend())===JSON.stringify(state.original_backend),"original backend changed");
  check(readFileSync(plist).equals(readFileSync(join(root,"backup/bot.plist"))),"installed plist changed");
  switchedAt=Date.now();
  state.switch_started_at=new Date(switchedAt).toISOString();save();
  rollbackTimer=setTimeout(()=>{interrupted=true;state.deadline_reached=true;void rollback().catch(()=>{state.rollback_error="deadline rollback unverified";save();});},450_000);
  check(command("/bin/launchctl",["bootout",label]).status===0,"original job bootout failed");bootedOut=true;
  await until(()=>originalJob()===null&&!processExists(state.original_bot_pid),15_000,"original poller did not exit");
  check(JSON.stringify(await backend())===JSON.stringify(state.original_backend),"original backend affected");
  poller=spawn(node,[botEntry,"--service-approved",botPath],{cwd:root,env:botEnvironment,stdio:["ignore","pipe","pipe"]});
  for(const stream of [poller.stdout,poller.stderr])stream.on("data",chunk=>{botOutput=(botOutput+chunk.toString()).slice(-8000);});
  await once(poller,"spawn");
  await until(()=>{check(alive(poller),"bounded poller exited");return botOutput.includes("Supervised continuation ready");},15_000,"bounded poller readiness deadline");
  state.test_poller_pid=poller.pid;
  await send("仅临时接回之前通过三项测试的原会话，不重跑自动任务、不新建事件。请从【下一条消息送达后】起 5 分钟内，复制下一条全部文字并发送一次；也可按该消息下的复制按钮后粘贴发送。不要发送旧文本，不要复制本说明，不要重复发送。完成或到时恢复原 Bot 和默认回调更新过滤。");
  state.instruction_message_id=(await send(text,true)).message_id;
  state.instruction_delivered_at=new Date().toISOString();
  state.user_window_deadline_at=new Date(Date.now()+300_000).toISOString();
  state.maximum_switch_window_ms=450_000;
  state.result="AWAITING_REAL_TELEGRAM_USER";save();
  console.log("A9 NEW exact instruction delivered with copy button; five-minute user window starts now.");
  step="human-continuation";
  await until(()=>{check(alive(poller)&&!interrupted,"poller stopped or bounded deadline");return existsSync(humanDispatch);},300_000,"no authorized real user continuation received in five-minute window");
  if(regressing)state.regression_tasks=1;else state.model_tasks=2;save();
  await until(async()=>{
    const repository=await json("/autocal/repository");
    return !repository.blocked&&repository.last_completed?.session===session&&repository.last_completed?.run_id!==state.previous_completion_run;
  },90_000,"human continuation did not reach verified stop");
  await until(async()=>{
    try {const response=await request("/autocal/readiness");return response.ok&&(await response.json()).ready;}
    catch(error){if(error.cause?.code==="ECONNREFUSED"||error.cause?.code==="ECONNRESET")return false;throw error;}
  },20_000,"replacement executor readiness after verified human stop");
  const after=(await json(`/api/session/${session}/message?order=desc&limit=100`,{direct:true})).data;
  const fresh=after.filter(item=>!state.history_before.includes(item.id));
  check(fresh.some(item=>item.type==="user"&&JSON.stringify(item).includes(humanNonce)),"nonce-bearing real user history missing");
  const answers=fresh.filter(item=>item.type==="assistant");
  check(answers.length>0&&answers.some(item=>JSON.stringify(item).includes("InvoiceTotalTests")),"original-session test-name response not evidenced");
  check(answers.every(item=>item.model?.providerID==="openrouter"&&item.model?.id===modelID&&Number.isFinite(item.time?.completed)),"actual human model identity/completion mismatch");
  const answerText=answers.flatMap(item=>item.content.filter(part=>part.type==="text").map(part=>part.text)).join("\n");
  check(/(?:3|三)/.test(answerText)&&/(?:OK|通过|成功|passed)/i.test(answerText),"human answer did not identify three passing cases");
  if(continuing)check(immutableAutomaticEvidence()===state.automatic_evidence_before_human,"human continuation changed automatic result/outboxes/files");
  state.human_history_ids=fresh.map(item=>item.id);state.human_answer_verified=true;
  state.human_stop=(await json("/autocal/repository")).last_completed;
  await stopChild(poller,20_000);
  await stopService();await startService();
  const retained=(await json(`/api/session/${session}/message?order=desc&limit=100`,{direct:true})).data;
  check(fresh.every(item=>retained.some(value=>value.id===item.id)),"human context not preserved after restart");
  state.human_restart_history_preserved=true;
  if(continuing)check(immutableAutomaticEvidence()===state.automatic_evidence_before_human,"restart changed immutable automatic evidence");
  state.automatic_result_outboxes_files_unchanged=true;
  check(answerText.length<=3000&&!answerText.includes("```"),"answer requires bounded manual review before delivery");
  durable(join(regressing?roleDirectory:root,"verified-answer.json"),{session_id:session,text:answerText},true);
  await send(`原会话本次实际回答：\n\n${answerText}`);
  if(regressing){
    const grant=JSON.parse(readFileSync(join(roleDirectory,"approval.json")));
    for(const name of ["approval.json","automatic.json","human.json","human-dispatched.json"])
      check(sha(readFileSync(join(allowance,name)))===grant.original_sha256[name],"old consumed allowance changed");
    state.old_allowance_unchanged=true;state.regression_actual_answer_delivered=true;state.regression_passed=true;
  }
  await send("原会话追问已通过：test_invoice.InvoiceTotalTests，3 项用例全部通过。已核验同一会话、指定模型、重启后原历史，以及自动结果和报告台账未被改写。现在恢复原 Bot，请勿重复提交任务。");
  state.result=regressing?"A9_REGRESSION_PASSED_TEXT_ONLY":"A9_PASSED_TEXT_ONLY";save();
}catch(error){
  state.result="A9_INCOMPLETE";state.failed_step=step;
  state.failure=String(error?.message??"failure").replace(/https?:\/\/\S+/g,"[redacted-url]").slice(0,240);
  state.model_tasks=Number(existsSync(join(allowance,"automatic.json")))+Number(existsSync(join(allowance,"human.json")));
  if(regressing)state.regression_tasks=Number(existsSync(join(roleDirectory,"human.json")));
  save();console.log(`A9 incomplete at ${step}; no task retry. Bounded rollback follows.`);
}finally{
  try{await rollback();}catch{state.rollback_error="Rollback not completely verified; retain private state and credentials";}
  if(state.owned_resources_stopped&&!bootedOut) {
    for(const path of [join(root,"authorized-fields.json"),join(root,"telegram-token"),configPath,botPath,join(runtime,"config/opencode/opencode.json")]){
      if(existsSync(path))unlinkSync(path);
    }
    state.staged_credentials_removed=true;
  }
  state.finished_at=new Date().toISOString();save();
  console.log(JSON.stringify({result:state.result,events:state.events,model_tasks:state.model_tasks,
    rollback_verified:state.rollback_verified??false,owned_resources_stopped:state.owned_resources_stopped??false,
    regression_tasks:state.regression_tasks,failed_step:state.failed_step,failure:state.failure,downtime_ms:state.downtime_ms}));
  if(!["A9_PASSED_TEXT_ONLY","A9_REGRESSION_PASSED_TEXT_ONLY"].includes(state.result)||!state.rollback_verified||!state.owned_resources_stopped)process.exitCode=1;
}
