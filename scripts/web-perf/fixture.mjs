import { createReadStream, existsSync, statSync, readFileSync } from 'node:fs';
import { createServer } from 'node:http';
import { once } from 'node:events';
import { join } from 'node:path';

// Synthetic data only. The wasm UI CSP mirrors crates/workbench-web/src/security.rs.
const assetHeaders = {
  'Content-Security-Policy': "default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self'; img-src 'self' data:; font-src 'self'; connect-src 'self'; manifest-src 'self'; base-uri 'none'; frame-ancestors 'none'; object-src 'none'; require-trusted-types-for 'script'; trusted-types 'none'",
  'Cross-Origin-Opener-Policy': 'same-origin',
  'Cross-Origin-Embedder-Policy': 'require-corp',
};
const contentTypes = { html: 'text/html; charset=utf-8', css: 'text/css; charset=utf-8', js: 'text/javascript; charset=utf-8', wasm: 'application/wasm', webmanifest: 'application/manifest+json', svg: 'image/svg+xml' };
export const rowCounts = { control50: 50, replay250: 250, replay1000: 1000 };
const coreStatus = {state:"ready", retention_reasons:[], running:{turns:0,tool_calls:0,waiting_lanes:0,shell_jobs:0,clients:0}, tool_sandbox:"unavailable"};
const topic = 'Read the migration proof; the write lock and fallback are kept unchanged. ';
const lane = {lane_id:'lane-1',thread_id:'thr-1',lead_thread_id:'lead', policy:'attached',management_revision:'3',brief_revision:'2', objective_preview:topic.repeat(9), root_run:'run-root',generation:'1',start:'started',last_activity_at:'1700000000000',latest_report_status:'ready',revision:'1'};
const question = {id:'q-1',requester:{run:'run-root',thread:'thr-1',root_run:'run-root'},target:{type:'user'},management_revision:'3',routing_revision:'1',blocking:true,group:{id:'qgroup-1',title:'Fallback review',index:0,size:1},heading:'Review the fallback',body:topic.repeat(12),options:['Keep the old route','Use the new route'],revision:'2',sequence:'1',raised_by:{actor:'agent',agent_run_id:'run-root',surface:'none'}};
const report = {seq:'4',status:'ready',summary:topic.repeat(11),needs_human:false,management_revision:'3',brief_revision:'2',created_at:'1700000000001'};
const items = [
  {type:"core_status",payload:coreStatus},
  {type:"project",payload:{id:"proj-1",display_name:"evorch",thread_count:1,revision:"1"}},
  {type:"thread",payload:{id:"thr-1",project:"proj-1",title:"Mobile transcript fixture",state:"idle",lead_thread:"lead",revision:"1",updated_at:"1700000000000"}},
  {type:"thread",payload:{id:"lead",project:"proj-1",title:"Lead fixture",state:"idle",revision:"1",updated_at:"1"}},
  {type:"question",payload:question}
];
const inlineRow = (i) => ({thread:"thr-1", run:"run-root", index:`${i}`,
  role:i%2 ? "assistant" : "user", content: {type:"inline",payload:{text:i%2 ?
    `**Assistant ${i}** — Here is the review for the mobile thread.\n\n- The important data arrives through the connection helper.\n- See \`fn example_${i}()\` and its scroll behavior.\n\n\`\`\`rust\nfn example_${i}() {\n    println!("frame without a hidden dependency");\n}\n\`\`\`` :
    `User ${i} — Could you check the engineering notes and verify this scrolls on mobile?`}}});
const races=()=>['Owner: review the potential lock order.', '入力を保持しながらスクロールした時に順序が変わらないこと。', 'Check the fallback before returning the response.'].join(' ');
const richRow = i => {
  const base=inlineRow(i);
  if (i%10===4 || i%10===7) {
    return {...base,role:'tool',tool:{tool_name:i%10===4?'lane_report':'lane_new',call_id:'call-'+i,input_summary:'Validate the lane outcome for entry '+i,status:'succeeded',detail:{type:'inline',payload:{text:races().repeat(5)}}},content:{type:'inline',payload:{text:topic.repeat(8)}}};
  }
  base.content.payload.text += '\n\n'+races()+(i%2===1 ? '\n\n'+topic.repeat(i%5===1?12:3) : '');
  return base;
};

const history = Array.from({ length: 50 }, (_, index) => richRow(index));

function json(res, value, record) {
  const body = JSON.stringify(value);
  record.responseBytes = Buffer.byteLength(body);
  if (record.started !== undefined) record.handlerMs = performance.now() - record.started;
  res.writeHead(200, { 'Content-Type': 'application/json' }).end(body);
}

function packet(event, id, data) {
  return `event: ${event}\nid: ${id}\ndata: ${JSON.stringify(data)}\n\n`;
}

export async function startFixture(dist, protocolVersion, { includeQuestion = true, threadCount = 0 } = {}) {
  const manifest = JSON.parse(readFileSync(join(dist, 'dist-manifest.json')));
  const assets = new Set(manifest.files.map(({ path }) => path));
  const requests = [], transfers = [];
  const streams = new Set();
  let sequence = 1, lastRequestAt = performance.now();
  let snapshotItems = includeQuestion ? items : items.filter(item => item.type !== 'question');
  const listThreads = new Map();
  const summaryTree = protocolVersion >= 56;
  if (threadCount) {
    const project = { ...items[1].payload, thread_count: threadCount };
    const target = { ...items[2].payload, lead_thread: undefined };
    listThreads.set(target.id, target);
    for (let i = 1; i < threadCount; i++) {
      const id = `thread-${String(i).padStart(4, '0')}`;
      listThreads.set(id, {
        id, project: project.id, title: `Fixture ${i} — ${topic.slice(0, i % topic.length)}`,
        state: 'idle', revision: '1', updated_at: String(1700000000000 - i),
      });
    }
    for (const [id, thread] of listThreads) {
      if (!summaryTree) break;
      if (Number(id.slice(7)) % 2 === 1) thread.archived = true;
      thread.tree = { family: id, ...(id === 'thr-1' ? { root_run: 'run-root' } : {}) };
    }
    snapshotItems = [items[0], { type: 'project', payload: project },
      ...Array.from(listThreads.values(), payload => ({ type: 'thread', payload }))];
  }
  const snapshotPage = (start = 0, limit = threadCount ? 200 : snapshotItems.length) => ({
    items: snapshotItems.slice(start, start + limit), snapshot_revision: '1',
    ...(start + limit < snapshotItems.length ? { next_cursor: String(start + limit) } : {}),
  });
  const failures = [];
  const hello = {
    status: 'ok', adapter: { name: 'workbench-web', version: '0.1.0' },
    hello: {
      protocol_version: protocolVersion, instance_epoch: '7', core: '0'.repeat(64),
      capabilities: ['commands.v1', 'queries.v1', 'snapshot_events.v1', 'input_receipts.v1', 'approvals.v1', 'questions.v1', 'committed_bodies.v1', 'conversation.v1', 'setup_assistant.v1'],
      limits: { max_body_chunk_bytes: 65536, max_frame_bytes: 1048576, max_in_flight_requests: 64, subscription_queue_bytes: 4194304, subscription_queue_events: 1024 },
      server_build: { name: 'evorch-core', version: '0.1.0' }, status: coreStatus,
    },
  };
  const server = createServer(async (req, res) => {
    const url = new URL(req.url, 'http://localhost');
    if (req.method === 'GET' && url.pathname.startsWith('/next/')) {
      const name = url.pathname.slice(6) || 'index.html';
      if (!assets.has(name)) return res.writeHead(404).end();
      const compressed = req.headers['accept-encoding']?.split(',').some(v => v.trim() === 'br') && assets.has(name + '.br');
      const file = join(dist, name + (compressed ? '.br' : ''));
      if (!existsSync(file)) return res.writeHead(404).end();
      const bytes = statSync(file).size;
      transfers.push({ kind: 'asset', name, bytes, encoding: compressed ? 'br' : 'identity' });
      res.writeHead(200, { ...assetHeaders, 'Content-Type': contentTypes[name.split('.').at(-1)] ?? 'application/octet-stream', 'Content-Length': bytes, ...(compressed ? { 'Content-Encoding': 'br' } : {}) });
      const asset = createReadStream(file);
      res.once('close', () => asset.destroy());
      asset.on('error', error => { failures.push(error.message); res.destroy(); });
      return asset.pipe(res);
    }
    if (req.method === 'GET' && url.pathname === '/api/v1/health') {
      const record = { kind: 'health' };
      transfers.push(record);
      return json(res, hello, record);
    }
    if (req.method === 'GET' && url.pathname === '/api/v1/events') {
      if (sequence !== 1 || streams.size) failures.push('Unexpected SSE reconnect: the fixture cannot replay a cut');
      res.writeHead(200, { 'Content-Type': 'text/event-stream', 'Cache-Control': 'no-store' });
      const started = performance.now();
      const snapshot = packet('subscription_started', '7:1', {
        subscription_id: 'sub-0', snapshot_id: 'snap-0', high_water: { core_epoch: '7', sequence: '1' },
        initial_page: snapshotPage(),
      });
      transfers.push({ kind: 'snapshot', bytes: Buffer.byteLength(snapshot),
        ...(threadCount ? { handlerMs: performance.now() - started } : {}) });
      res.write(snapshot);
      streams.add(res);
      res.once('close', () => streams.delete(res));
      return;
    }
    if (req.method !== 'POST' || url.pathname !== '/api/v1/request') return res.writeHead(404).end();
    try {
      const chunks = [];
      for await (const chunk of req) chunks.push(chunk);
      const body = Buffer.concat(chunks);
      const started = performance.now();
      const request = JSON.parse(body);
      const q = request.payload.payload;
      const rec = { namespace: request.payload.type, kind: q.type, requestBytes: body.length,
        ...(threadCount ? { started, id: request.request_id, thread: q.payload?.thread } : {}) };
      requests.push(rec);
      lastRequestAt = performance.now();
      const ok = (type, payload) => json(res, { request_id: request.request_id, status: 'success',
        payload: { type: 'query', payload: { type: request.payload.type, payload: { type, payload } } },
      }, rec);
      if (q.type === 'read_snapshot' && threadCount) {
        ok('snapshot', { snapshot_id: 'snap-0', high_water: { core_epoch: '7', sequence: '1' },
          page: snapshotPage(Number(q.payload.page.cursor), q.payload.page.limit) });
      } else if (q.type === 'read_committed_history') {
        // Only the initial 50 come from history. The replay uses the same SSE path as live commits.
        if (q.payload.thread !== 'thr-1' || q.payload.page.limit < 50) failures.push('Unexpected history request');
        ok('committed_history', { items: history, snapshot_revision: '1' });
      } else if(q.type==="list_families" || q.type==="list_projects") {
        const projects = q.type==="list_projects";
        ok(projects?"projects":"families",{items:projects?[snapshotItems[1].payload]:[],snapshot_revision:"1"});
      } else if(q.type==='list_lanes') { ok('lanes',{items:[lane],snapshot_revision:'1'});
      } else if(q.type==='get_lane') {ok('lane',{summary:lane,latest_report:report,delivery:{held:false,pending_count:0},attention:[]});
      } else if(q.type==='list_root_runs' || q.type==='list_run_details') { ok('run_details',{items:[],snapshot_revision:'1'});
      } else if(q.type==='get_question_group_context') {ok('question_group_context',{thread:'thr-1',group_id:'qgroup-1',reports:[]});
      } else if(q.type==="get_project_access") {
        ok("project_access",{project:"proj-1",name:"evorch",root:"/workspace",trust:"approved",allowed_directories:[],revision:"1"});
      } else if(q.type==="get_thread_detail") {
        const id = q.payload.thread;
        const thread = listThreads.get(id);
        if (threadCount && !thread) throw new Error(`Unexpected thread detail: ${id}`);
        ok("thread_detail",{thread:id,project:"proj-1",title:thread?.title ?? (id==="lead"?"Lead fixture":items[2].payload.title),root_run:id==="lead"?"run-lead":id==="thr-1"?"run-root":undefined,model_choice:{type:"role_default"},extra_read_dirs:[],archived:threadCount > 0 && Number(id.slice(7)) % 2 === 1,pinned:false,revision:"1"});
      } else if(q.type==="model_choices") {
        const role={model:"fixture"};
        ok(q.type,{project:"proj-1",profiles:[],worker:role,orchestrator:role});
      } else if(q.type==="get_legacy_pending_questions" || q.type==="get_input_receipts" || q.type==="list_reminders") {
        ok(({get_legacy_pending_questions:"legacy_pending",get_input_receipts:"input_receipts",list_reminders:"reminders"})[q.type],{items:[],snapshot_revision:"1"});
      } else if(q.type==="list_skills") {
        ok("skills",[]);
      } else if(q.type==="get_new_thread_defaults") {
        ok("new_thread_defaults",{project:"proj-1"});
      } else if (q.type === 'get_provider_quotas') {
        // A project with no quota accounts has a valid empty reply. An error would
        // wake the UI on its retry timer during an otherwise isolated input window.
        ok('provider_quotas', { profiles: [] });
      } else {
        json(res,{request_id:request.request_id,status:"error",payload:{code:"unsupported_capability",message:"scripted bench fixture",retry:"never"}},rec);
      }
    } catch (error) {
      failures.push(error.message);
      res.writeHead(400).end();
    }
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  return {
    url: `http://127.0.0.1:${server.address().port}/next/#/${threadCount ? 'p/proj-1' : 't/thr-1'}`,
    threadCount, summaryTree,
    threadSnapshotBytes: snapshotItems.filter(item => item.type === 'thread').reduce((n, item) => n + Buffer.byteLength(JSON.stringify(item)), 0),
    digest: manifest.digest,
    diagnostic: manifest.diagnostic === true,
    requests, transfers, failures,
    quietMs: () => performance.now() - lastRequestAt,
    publish(index) {
      if (streams.size !== 1) throw new Error('Expected an open fixture SSE stream');
      const id = `7:${++sequence}`;
      const data = packet('ui_event', id, { subscription_id: 'sub-0', cursor: { core_epoch: '7', sequence: String(sequence) },
        event: { type: 'conversation', payload: { type: 'message_committed', payload: { message: richRow(index) } } },
      });
      for (const stream of streams) stream.write(data);
      return id;
    },
    close() {
      server.close();
      server.closeAllConnections();
    },
  };
}
