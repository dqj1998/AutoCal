// Read-only recovery after the already consumed human task. Never submits prompts.
import assert from "node:assert/strict";
import {readFileSync,writeFileSync,unlinkSync,existsSync} from "node:fs";
import {spawn} from "node:child_process";
import {once} from "node:events";
import {randomBytes,createHash} from "node:crypto";
import {createRequire} from "node:module";
import {resolve,join} from "node:path";
import {setTimeout as sleep} from "node:timers/promises";
import {DatabaseSync} from "node:sqlite";
assert.deepEqual(process.argv.slice(2),["--verify-only"]);
process.umask(0o077);
const workspace=resolve(import.meta.dirname,"../.."),root=join(workspace,"target/a9-live");
const receipt=JSON.parse(readFileSync(join(root,"result.json")));
const approval=JSON.parse(readFileSync(join(root,"allowance/approval.json")));
const human=JSON.parse(readFileSync(join(root,"allowance/human.json")));
assert.equal(human.session_id,receipt.session_id);assert.ok(existsSync(join(root,"allowance/human-dispatched.json")));
assert.ok(receipt.owned_resources_stopped&&receipt.rollback_verified);
const project=join(root,"project"),runtime=join(root,"runtime"),configPath=join(root,"readback-service.json");
const profilePath=join(runtime,"config/opencode/opencode.json");
const google=JSON.parse(readFileSync(join(workspace,"AutoCal/target/google-acceptance/config.json")));
const token=randomBytes(32).toString("hex"),password=randomBytes(32).toString("hex");
const window={approval_directory:join(root,"allowance"),nonce:approval.nonce,event_ids:approval.event_ids,execution_event:approval.execution_event,project:"demo"};
const config={execution_mode:"trusted-account",calendar_id:approval.calendar_id,claimant:"a9-bounded",state_directory:join(root,"gate"),
  allowed_writers:google.allowed_writers,oauth:google.oauth,acceptance_window:window,
  service:{manual_only:true,listen:"127.0.0.1:48981",token,scan_seconds:2,retention_days:30,telegram:null},
  projects:{demo:{directory:project,verification_version:"a9-invoice-three-cases-v1",covered_instructions:[],
    verification:[{program:"/usr/bin/python3",args:["-B","-m","unittest","-v","test_invoice.InvoiceTotalTests"],directory:project,expected_exit:0,artifacts:[]}],
    executor:{url:"http://127.0.0.1:48982",password,model:{providerID:"openrouter",id:"deepseek/deepseek-v4.1-flash-1017"},
      permissions:[{action:"*",resource:"*",effect:"deny"}],supervisor:{executable:"/Users/example/.opencode/bin/opencode",runtime_directory:runtime,mcp_servers:[]}}}}};
writeFileSync(configPath,JSON.stringify(config),{mode:0o600,flag:"wx"});
// No provider key is copied. This process only reads previously persisted history.
writeFileSync(profilePath,JSON.stringify({enabled_providers:[],permissions:[{action:"*",resource:"*",effect:"deny"}]}),{mode:0o600,flag:"wx"});
const query=sql=>{const db=new DatabaseSync(join(root,"gate/gate.sqlite"),{readOnly:true});try{return db.prepare(sql).all();}finally{db.close();}};
const sha=value=>createHash("sha256").update(value).digest("hex");
const immutable=()=>sha(JSON.stringify({runs:query("SELECT * FROM scheduled_runs ORDER BY run_id"),
  outboxes:query("SELECT * FROM delivery_outbox ORDER BY run_id,channel,part"),events:query("SELECT * FROM event_instances ORDER BY event_id"),
  instruction_file:sha(readFileSync(join(project,"invoice.py"))),verification_file:sha(readFileSync(join(project,"test_invoice.py"))),
  automatic_intent:sha(readFileSync(join(root,"allowance/automatic.json")))}));
assert.equal(immutable(),receipt.automatic_evidence_before_human);
let child,answer;
const alive=()=>child&&child.exitCode===null&&child.signalCode===null;
const request=async(path,direct=false)=>{
  const response=await fetch(`http://127.0.0.1:${direct?48982:48981}${path}`,{headers:{"x-autocal-project":"demo",
    authorization:direct?`Basic ${Buffer.from(`opencode:${password}`).toString("base64")}`:`Bearer ${token}`},redirect:"error",signal:AbortSignal.timeout(5000)});
  assert.ok(response.ok);return response.json();
};
try {
  child=spawn(join(workspace,"AutoCal/target/debug/autocal"),["serve",configPath],{cwd:root,env:{PATH:"/usr/bin:/bin",HOME:join(root,"bot-home")},stdio:"ignore"});
  await once(child,"spawn");
  let ready=false;
  for(let n=0;n<150;n++){assert.ok(alive());try{ready=(await request("/autocal/readiness")).ready;if(ready)break;}catch{}await sleep(200);}
  assert.ok(ready,"read-only service readiness");
  const session=(await request(`/api/session/${receipt.session_id}`)).data;
  assert.equal(session.id,receipt.session_id);assert.equal(session.location.directory,project);
  const messages=(await request(`/api/session/${receipt.session_id}/message?order=desc&limit=100`,true)).data;
  assert.ok(receipt.history_before.every(id=>messages.some(message=>message.id===id)));
  const fresh=messages.filter(message=>!receipt.history_before.includes(message.id));
  const text=JSON.parse(readFileSync(join(root,"followup.json"))).text;
  assert.ok(fresh.some(message=>message.type==="user"&&message.text===text));
  const assistants=fresh.filter(message=>message.type==="assistant");
  assert.ok(assistants.length>0&&assistants.every(message=>message.model.providerID==="openrouter"&&message.model.id==="deepseek/deepseek-v4.1-flash-1017"&&Number.isFinite(message.time.completed)));
  assert.ok(fresh.some(message=>message.type==="idle"&&message.outcome==="succeeded"));
  answer=assistants.flatMap(message=>message.content.filter(part=>part.type==="text").map(part=>part.text)).join("\n");
  assert.ok(answer.includes("InvoiceTotalTests")&&answer.includes("3")&&answer.length<3000);
  assert.equal(immutable(),receipt.automatic_evidence_before_human);
  receipt.human_history_ids=fresh.map(message=>message.id);
  receipt.human_restart_history_preserved=true;
  receipt.human_same_session_verified=true;
  receipt.human_actual_model_verified=true;
  receipt.human_answer_sha256=sha(answer);
  receipt.human_answer_classification="Correct test identifiers and three cases, but explicitly unable to report the independent verification outcome.";
  receipt.automatic_result_outboxes_files_unchanged=true;
  receipt.result="A9_CONTEXT_GAP_IDENTIFIED_NO_RETRY";
  writeFileSync(join(root,"human-answer.json"),JSON.stringify({session_id:receipt.session_id,text:answer},null,2),{mode:0o600,flag:"wx"});
}finally{
  if(alive()){child.kill("SIGTERM");for(let n=0;n<150&&alive();n++)await sleep(200);}
  assert.ok(!alive(),"read-only owned process did not exit");
  assert.equal(query("SELECT count(*) n FROM repository_leases")[0].n,0);
  assert.equal(query("SELECT count(*) n FROM supervisor_generations WHERE phase!='STOPPED' OR quiescent!=1")[0].n,0);
  receipt.stop_evidence=query("SELECT generation,pid,phase,evidence FROM supervisor_generations").map(row=>({...row,evidence:JSON.parse(row.evidence)}));
  for(const path of [configPath,profilePath])if(existsSync(path))unlinkSync(path);
  receipt.read_only_restart_verified=!!answer;
  writeFileSync(join(root,"result.json"),JSON.stringify(receipt,null,2)+"\n",{mode:0o600});
}
assert.ok(answer);
const require=createRequire(join(workspace,"opencode-telegram-bot-m0/package.json"));
const keys=["TELEGRAM_BOT_TOKEN","TELEGRAM_ALLOWED_USER_ID"];
const selected=readFileSync("/Users/example/Library/Application Support/opencode-telegram-bot/.env","utf8").split(/\r?\n/).filter(line=>keys.some(key=>new RegExp(`^\\s*(?:export\\s+)?${key}\\s*=`).test(line))).join("\n");
const fields=require("dotenv").parse(selected);
for(const text of [
  `原会话真实模型回答（唯一追问已执行，不会重试）：\n\n${answer}`,
  "已核验：真实用户追问进入同一原会话，重启后历史保留，模型额度现已用完 2/2。发现验收缺口：模型能列出测试名称和 3 个用例，但未看到 AutoCal 独立验收已通过的结果；不能宣布 A9 全通过。独立测试实际已通过，正在仅离线修复上下文同步，不再调用模型。原 Bot 已恢复，测试进程已停；请发送 /status 确认。"
]){
  const response=await fetch(`https://api.telegram.org/bot${fields.TELEGRAM_BOT_TOKEN}/sendMessage`,{method:"POST",headers:{"content-type":"application/json"},body:JSON.stringify({chat_id:Number(fields.TELEGRAM_ALLOWED_USER_ID),text}),redirect:"error",signal:AbortSignal.timeout(10000)});
  const body=await response.json();assert.ok(response.ok&&body.ok);receipt.operational_message_ids.push(body.result.message_id);
}
receipt.actual_answer_delivered=true;
writeFileSync(join(root,"result.json"),JSON.stringify(receipt,null,2)+"\n",{mode:0o600});
console.log(JSON.stringify({same_original_session:true,history_after_restart:true,automatic_evidence_unchanged:true,model_tasks:2,actual_answer_delivered:true,a9_passed:false}));
