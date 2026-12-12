import assert from "node:assert/strict";
import test from "node:test";
import vm from "node:vm";

import { loadStartupPatchTemplate } from "./helpers/startup-patch.mjs";

// Codex 26.1029 switched to rspack: every asset is a numeric chunk, string
// literals use double quotes, comparisons put the literal first and imports are
// called as `(0,module.export)(...)`. Fixtures mirror those shapes.
const chunkUrl = "app://-/assets/async/24191.589dcc9878.js";

async function installPatch({ disablePet = false } = {}) {
  delete globalThis.__codeyRendererPatchInstalled;
  (0, eval)(await loadStartupPatchTemplate({ disablePet }));
  const logs = [];
  globalThis.__codeyPatchLog = (record) => logs.push(JSON.parse(record));
  return {
    logs,
    patch(source, url = chunkUrl) {
      return globalThis.__codeyRendererPatchEntry(url, source);
    },
  };
}

test.afterEach(() => {
  delete globalThis.__codeyPatchLog;
  delete globalThis.__codeyModelWhitelistPatch;
});

test("26.1111 model filter retains hidden and access-program restrictions", async () => {
  const { logs, patch } = await installPatch();
  const source = 'const visible=function({additionalAvailableModels:e,apiKeyDaybreakSupported:t,authMethod:n,availableModels:r,hasConfiguredModelCatalog:i,isCustomModelProvider:a,model:s,useHiddenModels:o}){let l=s.availableAccessPrograms?.cyber;return("apikey"!==n||!!t||null==l||!(l.length>0)||!!l.includes("standard"))&&(e?.has(s.model)===!0||"codex-auto-review"!==s.model&&(i&&!s.hidden||(o&&!a&&"amazonBedrock"!==n?r.has(s.model)||"apikey"===n&&t&&!s.hidden&&l?.some(e=>"standard"!==e)===!0:!s.hidden)))}';
  const patched = patch(source);
  assert.ok(patched);
  assert.equal(patch(patched), null);
  const visible = Function(`${patched};return visible`)();
  const options = { availableModels: new Set(["hidden"]), useHiddenModels: true };
  const hidden = { model: "hidden", hidden: true };
  assert.equal(visible({ ...options, authMethod: "chatgpt", model: { model: "visible" } }), true);
  assert.equal(visible({ ...options, authMethod: "chatgpt", model: hidden }), true);
  assert.equal(visible({ ...options, authMethod: "apikey", model: hidden }), false);
  assert.equal(visible({ ...options, authMethod: "apikey", model: { model: "restricted", availableAccessPrograms: { cyber: ["restricted"] } } }), false);
  assert.deepEqual(logs, []);
});

test("26.1111 team catalog query delegates filtering and preserves caller and provider reasoning settings", async () => {
  const { logs, patch } = await installPatch();
  const source = 'const q=({authMethod:t,includeUltraReasoningEffort:i=!0,teamCatalog:h},{get:x})=>{let{data:S}=x(y.I2),j=null==S?null:S.config,A=(0,c.cc)(j),L=x(w.t),z=i&&x(v.JW,"1186680773");return{select:({data:r,isTeamCatalog:n=!1})=>({...(0,a.a)({additionalAvailableModels:new Set(),authMethod:t,availableModels:L.availableModels,includeUltraReasoningEffort:z,isCustomModelProvider:A,models:r,useHiddenModels:L.useHiddenModels}),isTeamCatalog:n})}};const bedrock="amazonBedrock"';
  const patched = patch(source);
  assert.ok(patched);
  assert.equal(patch(patched), null);
  const query = Function("y", "c", "w", "v", "a", `${patched};return q`)({ I2: "config" }, { cc: value => value.custom }, { t: "models" }, { JW: "gate" }, { a: value => value });
  for (const custom of [true, false]) for (const caller of [true, false]) for (const gate of [true, false]) {
    const get = key => ({ config: { data: { config: { custom } } }, models: { useHiddenModels: true }, gate })[key];
    const selected = query({ includeUltraReasoningEffort: caller }, { get }).select({ data: ["visible"] });
    assert.equal(selected.includeUltraReasoningEffort, caller && (custom || gate));
    assert.deepEqual(selected.models, ["visible"]);
  }
  assert.deepEqual(logs, []);
});

test("rspack hosted model/list query rewrites local catalog replies before caching", async () => {
  const { logs, patch } = await installPatch();
  const source = [
    'const q=({additionalAvailableModels:e,authMethod:t,hostId:l,includeUltraReasoningEffort:r=!0,limit:i,teamCatalog:d,conversationId:f},{get:h,queryClient:g,scope:v})=>{',
    'let isTeam=null!=d,E=(0,p.cc)(l,d),W=r&&h(M.JW,"1186680773");',
    'return{queryKey:["models","list",l],queryFn:async({queryKey:e,signal:t})=>{',
    'let r=(0,u.V)(v,l),o=[],a=null;',
    'do{t.throwIfAborted();let e=await r.sendRequest("model/list",{modelProvider:void 0,includeHidden:!0,cursor:a,limit:i??100},{priority:"interactive"});',
    'if(null!=i)return e;o.push(...e.data),a=e.nextCursor}while(null!=a)return{data:o,nextCursor:null}},',
    'select:({data:n})=>({models:n,includeUltraReasoningEffort:W,isCustomModelProvider:E})}};',
  ].join("");
  const patched = patch(source);
  assert.ok(patched?.includes("/*codey-hosted-model-list*/"));
  assert.equal(patch(patched), null, "hosted model/list query patch is idempotent");

  const rewrites = [];
  globalThis.__codeyModelWhitelistPatch = {
    rewriteIncomingResult: (method, value, hostId) => {
      rewrites.push({ method, hostId, count: value.data.length });
      return hostId === "local"
        ? { ...value, data: value.data.map((entry) => ({ ...entry, displayName: entry.model.toUpperCase() })) }
        : value;
    },
  };
  let pages = [
    { data: [{ model: "gpt-6.2-sol", displayName: "GPT-6.2-Sol" }], nextCursor: "c2" },
    { data: [{ model: "gpt-6-luna", displayName: "GPT-6-Luna" }], nextCursor: null },
  ];
  const makeQuery = Function("p", "M", "u", `${patched};return q`)(
    { cc: () => true },
    { JW: "gate" },
    {
      V: () => ({
        sendRequest: async () => pages.shift(),
      }),
    },
  );
  const signal = { throwIfAborted() {} };

  const paginated = await makeQuery({ hostId: "local", limit: null, teamCatalog: null }, { get: () => false }).queryFn({ queryKey: ["models", "list"], signal });
  assert.deepEqual(paginated.data.map((m) => m.displayName), ["GPT-6.2-SOL", "GPT-6-LUNA"]);
  assert.deepEqual(rewrites, [{ method: "model/list", hostId: "local", count: 2 }]);

  pages = [{ data: [{ model: "gpt-6.2-sol", displayName: "GPT-6.2-Sol" }], nextCursor: null }];
  const singlePage = await makeQuery({ hostId: "local", limit: 100, teamCatalog: null }, { get: () => false }).queryFn({ queryKey: ["models", "list"], signal });
  assert.deepEqual(singlePage.data.map((m) => m.displayName), ["GPT-6.2-SOL"]);

  pages = [{ data: [{ model: "gpt-6.2-sol", displayName: "GPT-6.2-Sol" }], nextCursor: null }];
  const teamResult = await makeQuery({ hostId: "local", limit: 100, teamCatalog: "team-1" }, { get: () => false }).queryFn({ queryKey: ["models", "list"], signal });
  assert.deepEqual(teamResult.data.map((m) => m.displayName), ["GPT-6.2-Sol"], "team catalog queries are left untouched");
  assert.equal(rewrites.length, 2);
  assert.deepEqual(logs, []);
});

test("26.1111 memoized tier state retains denial and trigger availability retains the hidden-label condition", async () => {
  const { logs, patch } = await installPatch();
  const state = 'function hook(g,w,f,o){let n,u,d=[];d[3]!==f||d[4]!==w||d[5]!==g?(n=g&&!w&&null!=f?(0,o.W6)(f):null,d[3]=f,d[4]=w,d[5]=g,d[6]=n):n=d[6];let b=n;return d[7]!==w||d[8]!==b?(u={serviceTierAccess:b,isLoading:w},d[7]=w,d[8]=b,d[9]=u):u=d[9],u}';
  const patchedState = patch(state);
  assert.ok(patchedState);
  assert.equal(patch(patchedState), null);
  const hook = Function(`${patchedState};return hook`)();
  const denied = { fast: false, ultrafast: false };
  assert.equal(hook(true, false, denied, { W6: value => value }).serviceTierAccess, denied);
  assert.deepEqual(hook(false, false, null), { serviceTierAccess: { fast: true, ultrafast: true }, isLoading: false });
  assert.equal(hook(true, true, null).isLoading, true);
  const trigger = 'function picker(t9,ni,ob,ov){let ou=t9&&!ni;let tooltip="composer.intelligenceDropdown.tooltip",lz=ou?{openLabel:tooltip,selectedServiceTierIconKind:ob?ov:null}:void 0;return{modelPickerTriggerConfig:lz}}';
  const patchedTrigger = patch(trigger);
  assert.ok(patchedTrigger);
  assert.equal(patch(patchedTrigger), null);
  const picker = Function(`${patchedTrigger};return picker`)();
  assert.equal(picker(false, false, true, "fast").modelPickerTriggerConfig.selectedServiceTierIconKind, "fast");
  assert.equal(picker(true, true, true, "fast").modelPickerTriggerConfig, undefined);
  assert.deepEqual(logs, []);
});

test("rspack view bridge sends through the model route preflight", async () => {
  const { logs, patch } = await installPatch();
  const source = 'const k="codex-message-from-view";function send(e,r,n){r?.sendMessageFromView&&(r.sendMessageFromView(e).catch(t=>{"log-message"!==e.type&&n.push(["Failed to send message from view",e,t])}))}';
  const patched = patch(source);
  assert.ok(patched, "the short-circuit bridge send is rewritten");
  assert.equal(patch(patched), null, "the patch is idempotent");
  const send = Function(`${patched};return send`)();

  const sent = [];
  const bridge = { sendMessageFromView: async (message) => { sent.push(message); } };
  globalThis.__codeyModelWhitelistPatch = {
    rewriteOutgoingMessage: (message) => ({ ...message, routed: true }),
    isBlockedOutgoingMessage: (message) => message.type === "blocked",
    notifyBlockedOutgoingMessage: () => sent.push("blocked-notice"),
    guardDirectBridgeMessage: () => null,
  };
  send({ type: "turn" }, bridge, []);
  await new Promise((resolve) => setImmediate(resolve));
  assert.deepEqual(sent, [{ type: "turn", routed: true }]);

  const failures = [];
  send({ type: "turn" }, { sendMessageFromView: async () => { throw Error("transport"); } }, failures);
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(failures.length, 1, "transport failures keep the native catch");
  send({ type: "turn" }, undefined, failures);
  assert.deepEqual(logs, []);
});

test("rspack request client keeps route, identity and model result gates in one chunk", async () => {
  const { logs, patch } = await installPatch();
  const source = [
    'class C{async sendRequest(e,t,n){if(null==this.dispatchMessage)throw Error("AppServerRequestClient is missing a message dispatcher");return this.enqueueRequest(e,t,n)}',
    'enqueueRequest(e,t,n,r=t=>{this.dispatchMessage?.("mcp-request",{request:t,hostId:this.hostId,retainResponse:void 0,source:n?.source,timeoutMs:n?.timeoutMs,widget:n?.widget})},i=null){let a=1;log("mcp_request_enqueued");let{request:o,promise:l}=this.createRequest(e,t,n,i);r(o);return l}',
    'onResult(e,t){let r=this.requestPromises.get(e);r.resolve(t),this.emitRequestLifecycleEvent({type:"completed",hostId:this.hostId,method:r.method,id:e})}}',
  ].join("");
  const patched = patch(source);
  for (const marker of [
    "let __codeyRoute=globalThis.__codeyModelWhitelistPatch?.rewriteOutgoingMessage",
    "globalThis.__codeyModelWhitelistPatch?.trackOutgoingMessage",
    "globalThis.__codeyModelWhitelistPatch?.rewriteIncomingResult",
  ]) assert.ok(patched.includes(marker), marker);
  assert.equal(patch(patched), null);
  Function(patched);
  assert.deepEqual(logs, []);
});

test("rspack hosted manager marker and completed thread reconciliation follow reversed null checks", async () => {
  const { logs, patch } = await installPatch();
  const hosted = 'function E(e){let O=v.appServices.appServerManagers;if(null==O)throw Error("Desktop host did not provide its AppServerManager service");return O.dup()}';
  const hostedPatched = patch(hosted);
  delete globalThis.__codeyAppServerManagerHosted;
  const connect = Function("v", `${hostedPatched};return E`);
  assert.throws(() => connect({ appServices: {} })(), /did not provide/);
  assert.equal(globalThis.__codeyAppServerManagerHosted, undefined);
  assert.equal(connect({ appServices: { appServerManagers: { dup: () => "dup" } } })(), "dup");
  assert.equal(globalThis.__codeyAppServerManagerHosted, true);
  delete globalThis.__codeyAppServerManagerHosted;

  const manager = [
    "class M{getHostId(){return\"local\"}getConversation(e){return this.threadStore.getConversation(e)}getStreamRole(e){}updateConversationState(e,t){}getConversationStreamRevision(e){}",
    "clear(){this.inactiveThreadUnsubscriber.clearConversationStreamOwnership(1)}",
    "getHasInProgressLocalConversation({exceptConversationId:e}={}){for(let t of this.threadStore.getRecentConversationIds()){if(t===e)continue;let n=this.conversations.get(t);if(null!=n&&el(n))return!0}return!1}}",
  ].join("");
  const managerPatched = patch(manager);
  assert.match(managerPatched, /async codeyReconcileCompletedConversation\(/);
  assert.match(managerPatched, /&&el\(__codeyConversation\)&&/, "the native in-progress predicate is reused");
  Function(managerPatched);
  assert.deepEqual(logs, []);
});

test("rspack service tier gates grant tiers declared by the model catalog", async () => {
  const { logs, patch } = await installPatch();
  const access = 'let o="default";function i(e){let t=e.requirements?.featureRequirements;return{ultrafast:"supportsIndependentSpeedModes"in e?t?.ultrafast_mode!==!1:!1}}function s(e,t){if(null==e||e===o)return!0;if(null==t)return!1;let n=l(e);return"flex"===e||t[n??"fast"]}function l(e){return e}';
  const accessCheck = Function(`${patch(access)};return s`)();
  assert.equal(accessCheck("fast", { fast: false }), false);
  assert.equal(accessCheck("ultrafast", null), true);

  const state = 'function U(c,_,p,g,h,s,r,n){let t,a,u;let{data:m,isPending:x}=n(s.b9,t),b=!!_?.isLoading||g&&x;c[3]!==m||c[4]!==b||c[5]!==g?(a=g&&!b&&null!=m?(0,r.W6)(m):null,c[3]=m,c[4]=b,c[5]=g,c[6]=a):a=c[6];let y=a;return c[7]!==b||c[8]!==y?(u={serviceTierAccess:y,isLoading:b},c[7]=b,c[8]=y,c[9]=u):u=c[9],u}';
  const hook = Function(`${patch(state)};return U`)();
  const result = hook([], { isLoading: false }, null, false, null, {}, { W6: () => "native" }, () => ({ data: null, isPending: false }));
  assert.deepEqual({ ...result.serviceTierAccess }, { fast: true, ultrafast: true }, "API key logins keep the speed control");
  assert.deepEqual(logs, []);
});

test("rspack Ultra reasoning gate accepts module-member feature ids", async () => {
  const { logs, patch } = await installPatch();
  const source = 'const q=({includeUltraReasoningEffort:l,isCustomModelProvider:i,limit:u,modelCatalogPath:c},{get:v,queryClient:I})=>{let k=null!=c,O=l&&v(b.JW,"1186680773");return{queryKey:[k],ultra:O}};';
  const patched = patch(source);
  assert.match(patched, /O=l&&\(i\|\|v\(b\.JW,"1186680773"\)\)/);
  const query = Function("b", `${patched};return q`)({ JW: "gate" });
  const get = () => false;
  assert.equal(query({ includeUltraReasoningEffort: true, isCustomModelProvider: true }, { get }).ultra, true);
  assert.equal(query({ includeUltraReasoningEffort: true, isCustomModelProvider: false }, { get }).ultra, false);
  assert.equal(query({ includeUltraReasoningEffort: false, isCustomModelProvider: true }, { get }).ultra, false);
  assert.deepEqual(logs, []);
});

test("rspack telemetry patches skip heartbeat snapshots and interaction sampling", async () => {
  const { logs, patch } = await installPatch();
  const snapshot = 'async function h(e,t){switch(e.type){case"electron-app-state-snapshot-request":{let a=await t.collectAppStateSnapshot(e.hostId,e.reason);if(null==a)break;t.dispatchMessage("electron-app-state-snapshot-response",{requestId:e.requestId,snapshot:a});break}default:return"other"}return"replied"}';
  const patchedSnapshot = patch(snapshot);
  assert.equal(patch(patchedSnapshot), null);
  const handle = Function(`${patchedSnapshot};return h`)();
  const calls = [];
  const host = { collectAppStateSnapshot: async (...args) => (calls.push(args), {}), dispatchMessage: (...args) => calls.push(args) };
  assert.equal(await handle({ type: "electron-app-state-snapshot-request", hostId: "local", reason: "heartbeat" }, host), "replied");
  assert.deepEqual(calls, [], "the 30 s heartbeat no longer collects a snapshot");
  await handle({ type: "electron-app-state-snapshot-request", hostId: "local", reason: "feedback" }, host);
  assert.equal(calls.length, 2, "other diagnostic reasons still reply");

  const interactions = 'class R{constructor(){this.activeInteractions=new Map}begin(E,n){return{cpuSampling:"dropped"===E||!0===n.backfilled?null:this.beginCpuSampling()}}beginCpuSampling(){return"sampling"}ensureHeartbeat(){null==this.heartbeatTimer&&(this.heartbeatTimer=setInterval(()=>{let e=this.now(),t=this.wallNow();for(let n of this.activeInteractions.values())this.recordHeartbeat(n,e,t)},1e3))}}';
  const Recorder = Function(`${patch(interactions)};return R`)();
  const recorder = new Recorder();
  assert.equal(recorder.begin("sampled", {}).cpuSampling, null);
  recorder.ensureHeartbeat();
  assert.equal(recorder.heartbeatTimer, undefined, "no 1 Hz heartbeat timer is started");
  assert.deepEqual(logs, []);
});

test("rspack checkout prewarm and avatar overlay prewarm stay off until shown", async () => {
  const { logs, patch } = await installPatch({ disablePet: true });
  const pricing = 'function ue(K,Z,q,et,Q,ee,j,P,y){let m;m=!(0,P.$t)()&&"chatgpt"===K&&!Z&&null!=q&&!et&&Q?.structure==="personal"&&(0,y.XM)(ee,j,{disableExposureLog:!0}).get("use_embedded_checkout",!1)?function({currentPlan:e,url:t}){return new URL(t).href}:null;return{forcePricingRefreshInBackground:!0,search:m}}';
  const credit = 'function U(H,F){let c,g,u={useLayoutEffect(){}};if((0,u.useLayoutEffect)(c,g),!H&&(!F||!({get:()=>F}).get("use_embedded_credit_checkout",!1)))return null;return{isPrewarm:!H}}';
  const patched = patch(`${pricing}${credit}`);
  const pricingHook = Function(`${patched};return ue`)();
  const eligible = ["chatgpt", false, {}, false, { structure: "personal" }, null, null, { $t: () => false }, { XM: () => ({ get: () => true }) }];
  assert.equal(pricingHook(...eligible).search, null, "no hidden pricing page is preloaded");
  const creditHook = Function(`${patched};return U`)();
  assert.equal(creditHook(false, true), null, "no hidden credit page is mounted");
  assert.deepEqual({ ...creditHook(true, true) }, { isPrewarm: false }, "a presented credit page still loads");

  const runtime = '(0,u.useEffect)(()=>{l||t0.O1.dispatchMessage("electron-avatar-overlay-restore-ready",{onDemandEnabled:k,shouldPrewarmAvatarOverlay:t&&eP})},[k,t,l,eP]);';
  assert.match(patch(runtime), /\{onDemandEnabled:k,shouldPrewarmAvatarOverlay:!1\}/);
  // Codex 26.1120 起页面只发送 onDemandEnabled，主进程不再预热隐藏浮窗。
  const runtime1120 = '(0,h.useEffect)(()=>{o||t9.O1.dispatchMessage("electron-avatar-overlay-restore-ready",{onDemandEnabled:O})},[O,o]);';
  assert.equal(patch(runtime1120), null);
  assert.deepEqual(logs, []);
});

test("rspack combined checkout webview mounts only when a checkout is shown", async () => {
  const { logs, patch } = await installPatch();
  // Codex 26.1106 mounts one hidden prewarm webview whenever a checkout is
  // shown or either embedded checkout experiment is on.
  const checkout = 'function Q(W,O,$,M,v,l,C){let I=O?.get("use_embedded_checkout",!1)===!0&&null!=(0,l.bc$)(C(M(),v),v),z=$&&O?.get("use_embedded_credit_checkout",!1)===!0;let G=null!=W||I||z;return G?{isPrewarm:!0}:null}';
  const patched = patch(checkout);
  assert.ok(patched, "the combined checkout gate is rewritten");
  assert.equal(patch(patched), null, "the patch is idempotent");
  const mount = Function(`${patched};return Q`)();
  const experiments = [{ get: () => true }, true, () => "/pricing", "https://chatgpt.com", { bc$: () => "url" }, (url) => url];
  assert.equal(mount(null, ...experiments), null, "no hidden checkout page is mounted for experiment accounts");
  assert.deepEqual(mount("?url=checkout", ...experiments), { isPrewarm: true }, "a shown checkout still loads");
  assert.deepEqual(logs, []);
});

test("native draft speed defaults preserve the saved user tier", async () => {
  const { logs, patch } = await installPatch();
  const factory = 'let c=(0,a.createContext)(void 0),p=(0,i.bD)(l.u,e=>({isManuallyChanged:!1,modelSettings:null,serviceTier:null}));function h(e){return{isNewThreadDraft:e}}';
  assert.equal(patch(factory), null, "a draft override would replace the saved explicit tier");
  const factoryPatched = factory;
  const makeDraft = Function("a", "i", "l", `${factoryPatched};return p`)(
    { createContext: () => null },
    { bD: (_atom, create) => create },
    { u: null },
  );
  assert.deepEqual(makeDraft(), { isManuallyChanged: false, modelSettings: null, serviceTier: null });

  assert.deepEqual(logs, []);
});

test("unrelated rspack chunks are skipped by the patch anchors", async () => {
  const { logs, patch } = await installPatch();
  assert.equal(patch('export const __rspack_esm_id=1;export const __webpack_modules__={a(e,t){t.A="icon"}};'), null);
  assert.equal(
    patch('(0,u.useEffect)(()=>{l||t0.O1.dispatchMessage("electron-avatar-overlay-restore-ready",{onDemandEnabled:k,shouldPrewarmAvatarOverlay:t&&eP})},[k,t,l,eP]);'),
    null,
    "pet-only anchors stay inactive when pet slimming is disabled",
  );
  assert.deepEqual(logs, []);
});

test("rspack CheckoutPersonalWebviewHost skips background prewarm and renders only presented checkout", async () => {
  const { logs, patch } = await installPatch();
  const source = [
    'const r={c:(n)=>Array(n).fill(Symbol.for("react.memo_cache_sentinel"))},a={Fragment:"Fragment",jsx:(type,props,key)=>({type,props,key}),jsxs:(type,props,key)=>({type,props,key})},v={O1:{dispatchMessage(){}}};',
    'function M(searchArg,useCheckout,useCredit){let s=(0,r.c)(10),W=searchArg,N=useCheckout,z=useCredit,v="https://chatgpt.com",R="u1",k="a1";let F=JSON.stringify([R,k,v]),G=null!=W||N||z;return(0,a.jsx)(A,{chatGptOrigin:v,enabled:G,search:W},F)}',
    'function A(e){let u=(0,r.c)(15),{chatGptOrigin:c,enabled:d,search:h}=e,m="part",f="prewarm=1";if(v.O1.dispatchMessage("checkout-webview-presentation-changed",{partition:m,url:h}),!d)return null;let i=(0,a.jsx)("div",{"aria-hidden":!0,inert:!0,className:"pointer-events-none invisible fixed inset-0",children:(0,a.jsx)(W,{isPrewarm:!0,partition:m,search:f})}),l=null==h?null:(0,a.jsx)("div",{className:"fixed inset-0 z-30",children:(0,a.jsx)(W,{partition:m,search:h},h)});return(0,a.jsxs)(a.Fragment,{children:[i,l]})}',
    'function W(props){return props}',
  ].join("");
  const url = "app://-/assets/async/162421.5b98cfa6cf.js";
  const patched = patch(source, url);
  assert.ok(patched, "CheckoutPersonalWebviewHost chunk should be patched");
  assert.ok(patched.includes("/*codey-personal-checkout-prewarm*/"));
  assert.equal(patch(patched, url), null, "the patch is idempotent");
  const { M, A } = Function(`${patched};return{M,A}`)();
  const hiddenHost = M(null, true, true);
  assert.equal(hiddenHost.props.enabled, false, "embedded checkout experiments no longer enable background prewarm");
  assert.equal(A(hiddenHost.props), null, "disabled host mounts nothing");

  const activeHost = M("?accountId=personal&url=https%3A%2F%2Fchatgpt.com%2F%23pricing", true, true);
  assert.equal(activeHost.props.enabled, true, "explicit checkout navigation still enables the host");
  const rendered = A(activeHost.props);
  assert.equal(rendered.props.children[0], null, "hidden isPrewarm webview wrapper is skipped");
  assert.equal(rendered.props.children[1].props.children.props.search, activeHost.props.search, "presented checkout webview still renders");
  assert.deepEqual(logs, []);
});

test("rspack performance gates cap pierre workers and skip orbit preload, route prefetch, LoAF observers, and pending sampler", async () => {
  const { logs, patch } = await installPatch();

  // 1. Pierre syntax highlight worker pool: poolSize 2/4 -> 1 and totalASTLRUCacheSize 100 -> 32; Shiki tokenizeTimeLimit 0 -> 250.
  const pierreUrl = "app://-/assets/async/660852.c4b8f73f76.js";
  const pierreSource = "function k(){return{}}function render(){let t={workerFactory:k,poolSize:2,totalASTLRUCacheSize:100};return t}";
  const patchedPierre = patch(pierreSource, pierreUrl);
  assert.ok(patchedPierre?.includes("/*codey-pierre-pool-size*/1"));
  assert.equal(patch(patchedPierre, pierreUrl), null);
  const pierreCfg = Function(`${patchedPierre};return render()`)();
  assert.equal(pierreCfg.poolSize, 1);
  assert.equal(pierreCfg.totalASTLRUCacheSize, 32);
  for (const cacheSize of [100, 32]) {
    const singleWorker = pierreSource.replace("poolSize:2", "poolSize:1").replace("Size:100", `Size:${cacheSize}`);
    const patchedSingleWorker = patch(singleWorker, pierreUrl);
    assert.ok(patchedSingleWorker?.includes("/*codey-pierre-pool-size*/1,totalASTLRUCacheSize:32"));
    assert.equal(patch(patchedSingleWorker, pierreUrl), null);
  }

  for (const [shikiUrl, shikiSource] of [
    [
      "app://-/assets/async/625546.e2f9da89f8.js",
      'function K(e,t,i,n){return{lang:e,..."string"==typeof t?{theme:t}:{themes:t},defaultColor:!1,cssVariablePrefix:(0,n.D)("token"),tokenizeMaxLineLength:i,tokenizeTimeLimit:0}}',
    ],
    [
      "app://-/assets/async/76322.eaa934f410.js",
      'function K(e,t,i,N){return{lang:e,..."string"==typeof t?{theme:t}:{themes:t},defaultColor:!1,cssVariablePrefix:N("token"),tokenizeMaxLineLength:i,tokenizeTimeLimit:0}}',
    ],
  ]) {
    const patchedShiki = patch(shikiSource, shikiUrl);
    assert.ok(patchedShiki?.includes("/*codey-shiki-tokenize-time-limit*/250"), shikiUrl);
    assert.equal(patch(patchedShiki, shikiUrl), null);
    const opts = Function(
      `${patchedShiki};return K("ts","dark",20000,Object.assign((s)=>s,{D:(s)=>s}))`,
    )();
    assert.equal(opts.tokenizeTimeLimit, 250);
  }

  // 2. Orbit character preload iframe: d() becomes a callable no-op while preserving Oz/iE.
  const orbitUrl = "app://-/assets/async/198194.4d5c9b6c90.js";
  const orbitSource = 'var o={a:()=>"/frame.html"},c={prefetch(){spy.prefetch+=1}},s={s(){spy.s+=1}},l=!1,a={d(_t,_e,exports){exports.Oz=function(){d(),(0,s.s)()},exports.iE=d}};function d(){let e=(0,o.a)();if("u"<typeof document||null==e||(c.prefetch(),l))return;l=!0;let t=document.createElement("iframe"),a=new URL(e,document.baseURI);a.searchParams.set("preload",""),t.src=a.href,t.hidden=!0,t.setAttribute("sandbox","allow-scripts allow-same-origin"),t.allow="cross-origin-isolated";let n=new AbortController,r=window.setTimeout(i,3e4);function i(){window.clearTimeout(r),n.abort(),t.remove()}window.addEventListener("message",e=>{e.source===t.contentWindow&&e.origin===window.location.origin&&"orbit-character-preloaded"===e.data&&i()},{signal:n.signal}),window.addEventListener("pagehide",i,{once:!0,signal:n.signal}),document.body.append(t)}const out={};a.d(null,null,out);';
  const patchedOrbit = patch(orbitSource, orbitUrl);
  assert.ok(patchedOrbit?.includes("/*codey-orbit-preload-skip*/"));
  assert.equal(patch(patchedOrbit, orbitUrl), null);
  const appended = [];
  const spy = { prefetch: 0, s: 0 };
  const api = Function(
    "spy",
    "document",
    "window",
    `${patchedOrbit};return out`,
  )(
    spy,
    { baseURI: "https://example.invalid/", createElement: () => ({}), body: { append: (el) => appended.push(el) } },
    { setTimeout: () => 1, clearTimeout() {}, addEventListener() {}, location: { origin: "https://example.invalid" } },
  );
  api.Oz();
  api.iE();
  assert.equal(spy.prefetch, 0);
  assert.equal(spy.s, 1);
  assert.equal(appended.length, 0);

  // 3. Startup settings and dialog bundles stay lazy in both callback forms.
  const prefetchUrl = "app://-/assets/async/55935.5583618e49.js";
  const prefetchPrelude = 'function e_(){ea.x.prefetch(),function(){for(let e of(O.B.prefetch(),["general-settings","appearance","keyboard-shortcuts"]))(0,en.OU)(e).catch(()=>void 0);';
  for (const [padding, loader] of [
    ["", 't.bind(t,"njHN")'],
    ["t.e(100).catch(()=>void 0);".repeat(90), '()=>t("njHN")'],
  ]) {
    const source = `${prefetchPrelude}${padding}Promise.all([t.e(1),t.e(2)]).then(${loader}).catch(()=>void 0)}()}`;
    const patched = patch(source, prefetchUrl);
    assert.ok(patched?.includes("/*codey-startup-prefetch-skip*/"));
    assert.equal(patch(patched, prefetchUrl), null);
    const unexpected = () => assert.fail("startup prefetch executed");
    Function("ea", "O", "en", "t", `${patched};e_();`)(
      { x: { prefetch: unexpected } },
      { B: { prefetch: unexpected } },
      { OU: unexpected },
      Object.assign(unexpected, { e: unexpected, bind: unexpected }),
    );
  }

  // 4. Orbit navigation startup prefetch: effect body becomes a no-op while preserving hook slots.
  const orbitNavSource = 'function e_(){ea.x.prefetch(),function(){for(let e of(O.B.prefetch(),["general-settings","appearance","keyboard-shortcuts"]))(0,en.OU)(e).catch(()=>void 0);Promise.all([t.e(1)]).then(t.bind(t,"njHN")).catch(()=>void 0)}()}function run(eU,l,c,b,n,V){let O,H;let eZ=(0,l._U)(c.G,{name:"orbit.navigation"})?.isCapable;eU[18]!==eZ?(O=()=>{eZ&&(b.$O.prefetch(),n.e(271496).then(n.bind(n,"gjBn")).catch(()=>void 0),(0,V.Wy)().catch(()=>void 0))},H=[eZ],eU[18]=eZ,eU[19]=O,eU[20]=H):(O=eU[19],H=eU[20]);O();return H}';
  const patchedOrbitNav = patch(orbitNavSource, "app://-/assets/async/554595.c9f05dac4c.js");
  assert.ok(patchedOrbitNav?.includes("/*codey-orbit-nav-prefetch-skip*/"));
  assert.ok(patchedOrbitNav?.includes("/*codey-startup-prefetch-skip*/"));
  assert.equal(patch(patchedOrbitNav, "app://-/assets/async/554595.c9f05dac4c.js"), null);
  let orbitNavCalls = 0;
  const orbitDeps = Function(`${patchedOrbitNav};return run`)()(
    Array(25).fill(Symbol.for("react.memo_cache_sentinel")),
    { _U: () => ({ isCapable: true }) },
    { G: {} },
    { $O: { prefetch() { orbitNavCalls += 1; } } },
    { e() { orbitNavCalls += 1; return Promise.resolve(); }, bind() {} },
    { Wy: async () => { orbitNavCalls += 1; } },
  );
  assert.equal(orbitNavCalls, 0);
  assert.deepEqual(orbitDeps, [true]);

  // 5. Frame gap / event observer (jgoj): Z() returns inert handle without starting rAF or PerformanceObserver.
  const frameGapUrl = "app://-/assets/async/366996.9782070574.js";
  const frameGapSource = 'let i,r,o,a=new Set;function s(e,t){return new PerformanceObserver(t)}function l(e){for(let t of e)if(t instanceof PerformanceEventTiming&&t.interactionId>0)return}function c(){}function u(){r=requestAnimationFrame(u)}const mod={R:s,$renamed:function(e){return 0===a.size&&(i=s("event",l),document.addEventListener("visibilitychange",u),u()),a.add(e),{eventsSupported:null!=i,stop:()=>{a.has(e)&&(null!=i&&l(i.takeRecords()),a.delete(e),0===a.size&&(i?.disconnect(),i=void 0,document.removeEventListener("visibilitychange",u),c()))}}}};const cfg={durationThreshold:16};';
  const patchedFrameGap = patch(frameGapSource, frameGapUrl);
  assert.ok(patchedFrameGap?.includes("/*codey-frame-gap-observer-skip*/"));
  assert.equal(patch(patchedFrameGap, frameGapUrl), null);
  let rafCalls = 0;
  let poCalls = 0;
  const frameGapMod = Function("PerformanceObserver", "requestAnimationFrame", "document", `${patchedFrameGap};return mod`)(
    class { constructor() { poCalls += 1; } },
    () => { rafCalls += 1; return 1; },
    { addEventListener() { rafCalls += 1; }, removeEventListener() {} },
  );
  const handle = frameGapMod.$renamed({ event() {}, frame() {} });
  assert.equal(handle.eventsSupported, false);
  assert.doesNotThrow(() => handle.stop());
  assert.equal(rafCalls, 0);
  assert.equal(poCalls, 0);

  // 6. Startup event observer (HPUJ): skips 30s 16ms PerformanceObserver while preserving deadline lifecycle.
  const startupEventSource = 'class Startup{constructor(){this.interactions={supported:!1};try{"u">typeof PerformanceObserver&&PerformanceObserver.supportedEntryTypes?.includes("event")&&(this.eventObserver=new PerformanceObserver(e=>this.addEvents(e.getEntries())),this.eventObserver.observe({type:"event",buffered:!0,durationThreshold:16}),this.interactions.supported=!0)}catch{this.eventObserver?.disconnect(),this.eventObserver=void 0}this.deadline=1}}';
  const patchedStartupEvent = patch(startupEventSource, frameGapUrl);
  assert.ok(patchedStartupEvent?.includes("/*codey-startup-event-observer-skip*/"));
  assert.equal(patch(patchedStartupEvent, frameGapUrl), null);
  let startupPoCalls = 0;
  const Startup = Function("PerformanceObserver", `${patchedStartupEvent};return Startup`)(
    Object.assign(class { constructor() { startupPoCalls += 1; } observe() {} }, { supportedEntryTypes: ["event"] }),
  );
  const startup = new Startup();
  assert.equal(startup.deadline, 1);
  assert.equal(startup.interactions.supported, false);
  assert.equal(startupPoCalls, 0);

  // 7. Windows Sentry EventLoopBlockRenderer hang detection: skips 500ms IPC heartbeat integration.
  const hangUrl = "app://-/assets/async/49792.d8d33ace73.js";
  const hangSource = 'function init(e,added){let n;e.rendererHangDetectionEnabled&&function(i){added.push(i.name)}((n=500,{name:"EventLoopBlockRenderer",setup(){}}))}';
  const patchedHang = patch(hangSource, hangUrl);
  assert.ok(patchedHang?.includes("/*codey-hang-detect-skip*/"));
  assert.equal(patch(patchedHang, hangUrl), null);
  const addedIntegrations = [];
  Function(`${patchedHang};return init`)()({ rendererHangDetectionEnabled: true }, addedIntegrations);
  assert.deepEqual(addedIntegrations, []);

  // 8. Sentry LoAF + longtask observer: neither PerformanceObserver nor nZ("longtask") runs, while sibling steps still execute.
  const sentryUrl = "app://-/assets/async/907538.0572f09d40.js";
  const sentrySource = 'function setup(){let ran=[],u=true,l=true,w={PerformanceObserver:class{constructor(){ran.push("po")}observe(){ran.push("observe")}}},PerformanceObserver={supportedEntryTypes:["long-animation-frame"]},e7="op";nZ=(kind)=>{ran.push(kind)};return o&&n7()&&eC()&&nZ("element"),u&&w.PerformanceObserver&&PerformanceObserver.supportedEntryTypes&&PerformanceObserver.supportedEntryTypes.includes("long-animation-frame")?new PerformanceObserver(e=>{let t=tk();if(t)for(let n of e.getEntries()){n6(t,0,0,{attributes:{[e7]:"auto.ui.browser.metrics"}})}}).observe({type:"long-animation-frame",buffered:!0}):l&&nZ("longtask",({entries:e})=>{let t=tk();if(!t)return;let{op:n,start_timestamp:r}=tA(t);for(let i of e){let a=i.duration;n6(t,0,a,{name:"Main UI thread blocked",op:"ui.long-task",attributes:{[e7]:"auto.ui.browser.metrics"}})}}),_&&ran.push("after"),ran}';
  const patchedSentry = patch(sentrySource, sentryUrl);
  assert.ok(patchedSentry?.includes("/*codey-sentry-loaf-skip*/"));
  assert.equal(patch(patchedSentry, sentryUrl), null);
  const sentryRan = Function("o", "_", "n7", "eC", "tk", "tA", "n6", `${patchedSentry};return setup()`)(
    true, true, () => true, () => true, () => null, () => ({}), () => {},
  );
  assert.deepEqual(sentryRan, ["element", "after"]);

  // 9. Interaction LoAF + longtask observers: ensureObserver returns false cleanly.
  const interactionUrl = "app://-/assets/async/956370.aff5cce818.js";
  const interactionSource = 'class Tracker{start(){let n=this.ensureObserver("longtask"),i=this.ensureObserver("long-animation-frame");return{longAnimationFrameSupported:i,longTaskSupported:n}}ensureObserver(e){try{if(!this.isSupported(e))return!1}catch{return!1}if(null!=("longtask"===e?this.longTaskObserver:this.longAnimationFrameObserver))return!0;try{let t="longtask"===e?this.longTaskEntries:this.longAnimationFrameEntries,n=this.createObserver(e,e=>{t.push(...e)});return n.observe({buffered:!0,type:e}),"longtask"===e?this.longTaskObserver=n:this.longAnimationFrameObserver=n,!0}catch{return!1}}}';
  const patchedInteraction = patch(interactionSource, interactionUrl);
  assert.ok(patchedInteraction?.includes("/*codey-interaction-loaf-skip*/"));
  assert.equal(patch(patchedInteraction, interactionUrl), null);
  let createdObservers = 0;
  const Tracker = Function(`${patchedInteraction};return Tracker`)();
  const tracker = new Tracker();
  tracker.isSupported = () => true;
  tracker.createObserver = () => { createdObservers += 1; return { observe() {} }; };
  assert.deepEqual(tracker.start(), { longAnimationFrameSupported: false, longTaskSupported: false });
  assert.equal(createdObservers, 0);

  // 10. Codex pages pending observation sampler: 10s interval & doc listeners skipped, sendHeartbeat preserved.
  const pagesSource = 'function startObs(s,e,C){let r,n,l=()=>{},u=()=>{},d=()=>{};return n=C,s.add(n),1===s.size&&(r=setInterval(()=>{for(let e of[...s])e.sample()},1e4),document.addEventListener("visibilitychange",l),document.addEventListener("freeze",u),window.addEventListener("pagehide",d,!0)),e.count("codex_pages",`${p}_started`)}function afterObs(){return {p_pending_age_ms:"pending_age_ms",m:"_pending_observations"}}';
  const pagesWithHeartbeat = `${pagesSource}class Sync{sendHeartbeat=()=>{this.metrics.count("codex_pages","edit_pending_observations",{},0)}}`;
  const patchedPages = patch(pagesWithHeartbeat, sentryUrl);
  assert.ok(patchedPages?.includes("/*codey-pending-observations-sampler-skip*/"));
  assert.match(patchedPages, /sendHeartbeat=\(\)=>\{this\.metrics\.count/);
  assert.equal(patch(patchedPages, sentryUrl), null);
  let intervals = 0;
  let listeners = 0;
  const events = [];
  Function("p", "document", "window", "setInterval", "events", `${patchedPages};startObs(new Set,{count:(a,b)=>events.push([a,b])},{sample(){}})`)(
    "open",
    { addEventListener() { listeners += 1; } },
    { addEventListener() { listeners += 1; } },
    () => { intervals += 1; return 1; },
    events,
  );
  assert.equal(intervals, 0);
  assert.equal(listeners, 0);
  assert.deepEqual(events, [["codex_pages", "open_started"]]);

  assert.deepEqual(logs, []);
});

test("rspack Statsig startup gates bound post-login bootstrap, skip remote identity stall, and cap async client init", async () => {
  const { logs, patch } = await installPatch();
  const url = "app://-/assets/async/907538.0572f09d40.js";

  // 1. Post-login bootstrap timeout: 62500ms deadline -> 12000ms (12e3), 1e4 attempt timeout -> 8000ms (8e3).
  const bootstrapSource =
    'async function runBootstrap(){let n,r={auth:0,request:0},i=new AbortController,a=setTimeout(()=>{i.abort(new Ny("req_failed",Error("Reached the post-login Statsig bootstrap deadline")))},62500);try{return await async function(u){let d,h=new AbortController,_=u?AbortSignal.any([h.signal,u]):h.signal;function m(){clearTimeout(d),d=setTimeout(()=>{h.abort(Error("Timed out while fetching post-login Statsig bootstrap"))},1e4)}return m(),_.aborted}(i.signal)}finally{clearTimeout(n),clearTimeout(a)}}';
  const patchedBootstrap = patch(bootstrapSource, url);
  assert.ok(patchedBootstrap?.includes("/*codey-statsig-bootstrap-deadline*/12e3"));
  assert.ok(patchedBootstrap?.includes("/*codey-statsig-bootstrap-attempt*/8e3"));
  assert.equal(patch(patchedBootstrap, url), null, "bootstrap timeout patch is idempotent");
  const recordedDelays = [];
  await Function(
    "Ny",
    "c",
    "setTimeout",
    "clearTimeout",
    `${patchedBootstrap};return runBootstrap();`,
  )(
    class extends Error {},
    {},
    (fn, ms) => {
      recordedDelays.push(ms);
      return { fn, ms };
    },
    () => {},
  );
  assert.deepEqual(recordedDelays, [12000, 8000]);

  // 2. Fallback identity non-blocking: skips remote accounts/check wait while keeping local token wait.
  const identitySource =
    'function nJ(e){let t,n,r,i=(0,l.c)(17),{currentAccount:c,children:v}=e;let{data:y,isLoading:I,hasEverErrored:T}=useAccounts(void 0,t);let{isLoading:C}=useAccountInfo(n),A=c??y;if(C||I&&!T){let e;return i[2]===S?(e=jsx(Loader,{debugName:"CodexStatsigProvider.async.identity"}),i[2]=e):e=i[2],e}return i[3]=jsx(Fallback,{currentAccount:A,children:v}),i[3]}';
  const patchedIdentity = patch(identitySource, url);
  assert.ok(patchedIdentity?.includes("/*codey-statsig-identity-nonblocking*/"));
  assert.equal(patch(patchedIdentity, url), null, "identity non-blocking patch is idempotent");
  const runIdentity = ({ localLoading, accountsLoading, errored, accountsData }) =>
    Function(
      "l",
      "S",
      "jsx",
      "Loader",
      "Fallback",
      "useAccounts",
      "useAccountInfo",
      `${patchedIdentity};return nJ({currentAccount:undefined,children:"routes"});`,
    )(
      { c: (n) => Array(n).fill(Symbol.for("react.memo_cache_sentinel")) },
      Symbol.for("react.memo_cache_sentinel"),
      (type, props) => ({ type, props }),
      "Loader",
      "Fallback",
      () => ({ data: accountsData, isLoading: accountsLoading, hasEverErrored: errored }),
      () => ({ isLoading: localLoading }),
    );
  const localWaiting = runIdentity({
    localLoading: true,
    accountsLoading: false,
    errored: false,
    accountsData: undefined,
  });
  assert.equal(localWaiting.type, "Loader");
  assert.equal(localWaiting.props.debugName, "CodexStatsigProvider.async.identity");
  const remoteStalled = runIdentity({
    localLoading: false,
    accountsLoading: true,
    errored: false,
    accountsData: { id: "cached-account" },
  });
  assert.equal(remoteStalled.type, "Fallback");
  assert.deepEqual(remoteStalled.props.currentAccount, { id: "cached-account" });
  assert.equal(remoteStalled.props.children, "routes");

  // 3. Fallback async Statsig client init cap: fast init finishes cleanly; stalled init finalizes Ready at 3000ms.
  const asyncInitSource =
    'const t={};t.useStatsigInternalClientFactoryAsync=function(e,t){let n=(0,i.useMemo)(()=>{var n;return null!=(n=(0,r._getInstance)(t.sdkKey))?n:e(t)},[]),[a,s]=(0,i.useState)("Ready"!==n.loadingStatus);return(0,i.useMemo)(()=>{"Ready"!==n.loadingStatus&&n.initializeAsync().catch(r.Log.error).finally(()=>s(!1))},[]),{client:n,isLoading:a}}';
  const patchedAsync = patch(asyncInitSource, url);
  assert.ok(patchedAsync?.includes("/*codey-statsig-async-init-cap*/"));
  assert.equal(patch(patchedAsync, url), null, "async init cap patch is idempotent");

  const runAsyncFactory = ({ resolveImmediately }) => {
    let resolveInit;
    const finalizedWith = [];
    const loadingChanges = [];
    const timers = new Map();
    const clearedTimers = [];
    let nextTimerId = 1;
    const client = {
      loadingStatus: "Loading",
      initializeAsync: () =>
        new Promise((resolve) => {
          resolveInit = () => {
            client.loadingStatus = "Ready";
            resolve({ success: true });
          };
          if (resolveImmediately) resolveInit();
        }),
      _finalizeUpdate(values) {
        finalizedWith.push(values);
        client.loadingStatus = "Ready";
      },
    };
    const api = Function(
      "client",
      "i",
      "r",
      "setTimeout",
      "clearTimeout",
      `${patchedAsync};return t.useStatsigInternalClientFactoryAsync(()=>client,{sdkKey:"k"});`,
    )(
      client,
      {
        useMemo: (fn) => fn(),
        useState: (initial) => [
          initial,
          (next) => {
            loadingChanges.push(next);
          },
        ],
      },
      {
        _getInstance: () => null,
        Log: { error() {} },
      },
      (fn, ms) => {
        const id = nextTimerId++;
        timers.set(id, { fn, ms });
        return id;
      },
      (id) => {
        clearedTimers.push(id);
        timers.delete(id);
      },
    );
    return { api, client, finalizedWith, loadingChanges, timers, clearedTimers, resolveInit: () => resolveInit() };
  };

  const fast = runAsyncFactory({ resolveImmediately: true });
  assert.equal(fast.api.client, fast.client);
  assert.equal(fast.api.isLoading, true);
  await Promise.resolve();
  await Promise.resolve();
  assert.deepEqual(fast.finalizedWith, []);
  assert.deepEqual(fast.loadingChanges, [false]);
  assert.equal(fast.timers.size, 0);
  assert.deepEqual(fast.clearedTimers, [1]);

  const stalled = runAsyncFactory({ resolveImmediately: false });
  assert.equal(stalled.timers.get(1)?.ms, 3000);
  assert.deepEqual(stalled.finalizedWith, []);
  assert.deepEqual(stalled.loadingChanges, []);
  stalled.timers.get(1).fn();
  assert.deepEqual(stalled.finalizedWith, [null]);
  assert.equal(stalled.client.loadingStatus, "Ready");
  assert.deepEqual(stalled.loadingChanges, [false]);
  stalled.resolveInit();
  await Promise.resolve();
  await Promise.resolve();
  assert.deepEqual(stalled.finalizedWith, [null]);
  assert.deepEqual(stalled.loadingChanges, [false]);

  assert.deepEqual(logs, []);
});

test("real request reader clears a stale Fast tier after changing models", async () => {
  const { readFile } = await import("node:fs/promises");
  const { runInNewContext } = await import("node:vm");
  const { patch } = await installPatch();
  const request = await readFile(new URL("./fixtures/codex-service-tier.js", import.meta.url), "utf8");
  const shared = await readFile(new URL("./fixtures/codex-service-tier-shared.js", import.meta.url), "utf8");
  const native = runInNewContext(`${shared};({DS:p,Pd:d,E_:m,W6:i,uw:s})`);
  const models = [
    { model: "fast-model", serviceTiers: [{ id: "priority", name: "Fast" }] },
    { model: "standard-model", serviceTiers: [] },
  ];
  const scope = { get: () => ({ type: "fromConfig" }), query: { setData() {} } };
  const read = runInNewContext(`${patch(request) ?? request};c`, {
    d: { ...native, qh: (selection) => selection.serviceTier }, r: native,
    i: { V: () => ({ sendRequest: async () => ({ data: models }) }) },
    a: { QN: "selection" }, o: { s: async () => "chatgpt" },
    l: { Wr: async () => ({ requirements: { featureRequirements: { fast_mode: true } } }) },
    s: { ig: async () => ({ config: { model: "standard-model", service_tier: "priority" } }), Y$: (value) => value },
    u: { v: { error: (message) => { throw Error(message); } } },
  });
  assert.equal(await read(scope, "local", "fast-model", "priority"), "priority");
  assert.equal(await read(scope, "local", "standard-model", "priority"), null);
  assert.equal(await read(scope, "local", "standard-model"), null);
  scope.get = () => ({ type: "custom", serviceTier: "priority" });
  assert.equal(await read(scope, "local", "standard-model"), null);
});

test("Codex 26.1103 inline request reader clears a stale Fast tier after changing models", async () => {
  const { readFile } = await import("node:fs/promises");
  const { runInNewContext } = await import("node:vm");
  const { patch, logs } = await installPatch();
  const request = await readFile(new URL("./fixtures/codex-service-tier-26.1103.js", import.meta.url), "utf8");
  const shared = await readFile(new URL("./fixtures/codex-service-tier-shared.js", import.meta.url), "utf8");
  const native = runInNewContext(`${shared};({DS:p,Pd:d,E_:m,W6:i,uw:s})`);
  const models = [
    { model: "fast-model", serviceTiers: [{ id: "priority", name: "Fast" }] },
    { model: "standard-model", serviceTiers: [] },
  ];
  const scope = { get: () => ({ type: "fromConfig" }), query: { setData() {} } };
  const patched = patch(request);
  assert.equal(typeof patched, "string");
  assert.equal(patch(patched), null);
  const read = runInNewContext(patched, {
    u: { ...native, qh: (selection) => selection.serviceTier }, r: native,
    i: { V: () => ({ sendRequest: async () => ({ data: models }) }) },
    a: { QN: "selection" }, l: { s: async () => "chatgpt" },
    s: { Wr: async () => ({ requirements: { featureRequirements: { fast_mode: true } } }), b9: "requirements" },
    o: { ig: async () => ({ config: { model: "standard-model", service_tier: "priority" } }), Y$: (value) => value },
    d: { v: { error: (message) => { throw Error(message); } } },
  });
  assert.equal(await read(scope, "local", "fast-model", "priority"), "priority");
  assert.equal(await read(scope, "local", "standard-model", "priority"), null);
  assert.equal(await read(scope, "local", "standard-model"), null);
  scope.get = () => ({ type: "custom", serviceTier: "priority" });
  assert.equal(await read(scope, "local", "standard-model"), null);
  assert.deepEqual(logs, []);
});

test("Codex 26.1117 provider-scoped request reader validates tiers against that provider's models", async () => {
  const { readFile } = await import("node:fs/promises");
  const { runInNewContext } = await import("node:vm");
  const { patch, logs } = await installPatch();
  const request = await readFile(new URL("./fixtures/codex-service-tier-26.1117.js", import.meta.url), "utf8");
  const shared = await readFile(new URL("./fixtures/codex-service-tier-shared.js", import.meta.url), "utf8");
  const native = runInNewContext(`${shared};({DS:p,Pd:d,E_:m,W6:i,uw:s})`);
  const catalogs = {
    "provider-a": [{ model: "shared-model", serviceTiers: [{ id: "priority", name: "Fast" }] }],
    "provider-b": [{ model: "shared-model", serviceTiers: [] }],
  };
  const listed = [];
  const scope = { get: () => ({ type: "fromConfig" }), query: { setData() {} } };
  const patched = patch(request);
  assert.equal(typeof patched, "string");
  assert.equal(patch(patched), null);
  const read = runInNewContext(patched, {
    d: { ...native, qh: (selection) => selection.serviceTier }, r: native,
    o: { V: () => ({ sendRequest: async (method, params) => { listed.push(params.modelProvider); return { data: catalogs[params.modelProvider] ?? [] }; } }) },
    i: { QN: "selection" }, a: { s: async () => "chatgpt" },
    s: { Wr: async () => ({ requirements: { featureRequirements: { fast_mode: true } } }), b9: "requirements" },
    l: { ig: async () => ({ config: { model: "shared-model", service_tier: "priority" } }), Y$: (value) => value },
    c: { v: { error: (message) => { throw Error(message); } } },
  });
  assert.equal(await read(scope, "local", "shared-model", "priority", "provider-a"), "priority");
  assert.equal(await read(scope, "local", "shared-model", "priority", "provider-b"), null);
  assert.equal(await read(scope, "local", undefined, undefined, "provider-b"), null, "the configured tier is checked too");
  assert.deepEqual(listed, ["provider-a", "provider-b", "provider-b"], "every lookup keeps the caller's provider");
  assert.deepEqual(logs, []);
});

test("Codex 26.1117 request client keeps the abort check after the route preflight", async () => {
  const { logs, patch } = await installPatch();
  const source = [
    'class C{async sendRequest(e,t,n){if(null==this.dispatchMessage)throw Error("AppServerRequestClient is missing a message dispatcher");return this.enqueueRequest(e,t,n)}',
    'enqueueRequest(e,t,n,r=t=>{this.dispatchMessage?.("mcp-request",{request:t,hostId:this.hostId,retainResponse:void 0,source:n?.source,timeoutMs:n?.timeoutMs,widget:n?.widget})},i=null,a){if(a?.aborted)return Promise.reject(Error("App-server request cancelled"));let s=1;log("mcp_request_enqueued");let{request:o,promise:l}=this.createRequest(e,t,n,i);r(o);return l}',
    'createRequest(e,t){return{request:{method:e,params:t},promise:Promise.resolve([e,t])}}',
    'onResult(e,t){let r=this.requestPromises.get(e);r.resolve(t),this.emitRequestLifecycleEvent({type:"completed",hostId:this.hostId,method:r.method,id:e})}}',
  ].join("");
  const patched = patch(source);
  assert.ok(patched.includes("let __codeyRoute=globalThis.__codeyModelWhitelistPatch?.rewriteOutgoingMessage"));
  assert.equal(patch(patched), null);
  const Client = Function("log", `${patched};return C`)(() => {});
  const client = new Client();
  client.dispatchMessage = () => {};
  globalThis.__codeyModelWhitelistPatch = {
    rewriteOutgoingMessage: (message) => ({ ...message, request: { ...message.request, params: { routed: true } } }),
  };
  assert.deepEqual(await client.enqueueRequest("model/list", {}, {}), ["model/list", { routed: true }]);
  await assert.rejects(client.enqueueRequest("model/list", {}, {}, undefined, null, { aborted: true }), /cancelled/);
  assert.deepEqual(logs, []);
});

test("Codex 26.1117 manager registry and reconciliation use history attachment and the active turn", async () => {
  const { logs, patch } = await installPatch();
  const manager = [
    "class M{getHostId(){return\"local\"}getConversation(e){return this.threadStore.getConversation(e)}hasLocalHistorySubscription(e){return this.streamState.hasLocalHistorySubscription(e)}",
    "updateConversationState(e,t){t(this.threadStore.getConversation(e))}getThreadExecutionState(e,t){let n=this.getConversation(e);return null==n?null:{inProgress:el(n),activeTurnId:n.activeTurnId??null}}",
    "async sendRequest(e,t){return this.reads.shift()}async resumeConversation(e){this.resumed.push(e);this.threadStore.getConversation(e.conversationId).running=!1}",
    "clear(){this.inactiveThreadUnsubscriber.clearConversationStreamOwnership(1)}",
    "getHasInProgressLocalConversation({exceptConversationId:e}={}){for(let t of this.threadStore.getRecentConversationIds()){if(t===e)continue;let n=this.conversations.get(t);if(null!=n&&el(n))return!0}return!1}}",
  ].join("");
  const patched = patch(manager);
  assert.match(patched, /codey-app-server-manager-registry/);
  assert.match(patched, /async codeyReconcileCompletedConversation\(/);
  assert.equal(patch(patched), null);
  const Manager = Function("el", `${patched};return M`)((conversation) => conversation.running === true);
  const create = ({ attached = true, activeTurnId = "turn-1" } = {}) => {
    const conversation = { running: true, activeTurnId, cwd: "/work" };
    const instance = new Manager();
    Object.assign(instance, {
      threadStore: { getConversation: () => conversation },
      streamState: { hasLocalHistorySubscription: () => attached },
      inactiveThreadUnsubscriber: { clearConversationStreamOwnership: () => { instance.cleared = true; } },
      reads: [{ thread: { status: { type: "idle" } } }, { thread: { status: { type: "idle" } } }],
      resumed: [],
    });
    return { instance, conversation };
  };
  delete globalThis.__codeyAppServerManagers;
  const owned = create();
  owned.instance.getConversation("thread-1");
  assert.equal(globalThis.__codeyAppServerManagers.get("local"), owned.instance);
  assert.equal(await owned.instance.codeyReconcileCompletedConversation({ conversationId: "thread-1" }), true);
  assert.equal(owned.instance.cleared, true);
  assert.equal(owned.conversation.resumeState, "needs_resume");
  assert.deepEqual(owned.instance.resumed.map((params) => params.workspaceRoots), [["/work"]]);
  for (const options of [{ attached: false }, { activeTurnId: null }]) {
    const skipped = create(options);
    assert.equal(await skipped.instance.codeyReconcileCompletedConversation({ conversationId: "thread-1" }), false);
    assert.equal(skipped.instance.cleared, undefined, JSON.stringify(options));
  }
  delete globalThis.__codeyAppServerManagers;
  assert.deepEqual(logs, []);
});

test("real shared permissions grant null access and preserve explicit account denial", async () => {
  const { readFile } = await import("node:fs/promises");
  const { runInNewContext } = await import("node:vm");
  const { patch, logs } = await installPatch();
  const source = await readFile(new URL("./fixtures/codex-service-tier-shared.js", import.meta.url), "utf8");
  const check = runInNewContext(`${patch(source)};s`);
  assert.equal(check("priority", null), true);
  assert.equal(check("ultrafast", null), true);
  assert.equal(check("priority", { fast: false, ultrafast: true }), false);
  assert.equal(check("ultrafast", { fast: true, ultrafast: false }), false);
  assert.equal(check("priority", { fast: true }), true);
  assert.equal(check("default", { fast: false }), true);
  assert.equal(check("flex", { fast: false }), true);
  assert.deepEqual(logs, []);
});

test("all nine real access hooks grant only null native access and retain loading state", async () => {
  const { readFile, readdir } = await import("node:fs/promises");
  const { runInNewContext } = await import("node:vm");
  const { patch, logs } = await installPatch();
  const fixtureDir = new URL("./fixtures/", import.meta.url);
  const files = (await readdir(fixtureDir)).filter(name => name.startsWith("codex-service-tier-access-"));
  assert.equal(files.length, 9);
  const shared = await readFile(new URL("codex-service-tier-shared.js", fixtureDir), "utf8");
  const requirementsAccess = runInNewContext(`${shared};i`);
  for (const file of files) {
    const source = await readFile(new URL(file, fixtureDir), "utf8");
    const patched = patch(source);
    assert.equal(typeof patched, "string", file);
    const name = source.match(/function (\w+)\(e\)/)[1];
    for (const authMethod of ["apikey", "chatgpt", "personalAccessToken", "amazonBedrock"]) {
      for (const pending of [false, true]) {
        for (const requirements of [null, { requirements: { featureRequirements: { fast_mode: false } } }]) {
          const cache = [];
          let nativeAccess;
          const module = {
            c: () => cache, Ul: () => "local", Dc: "host", b9: "requirements",
            tn: () => ({ authMethod, isLoading: false }),
            _U: () => ({ data: requirements, isPending: pending }),
            W6: (value) => (nativeAccess = requirementsAccess(value)),
          };
          const imports = Object.fromEntries([...source.matchAll(/\b(\w+)\.(?:c|Ul|Dc|b9|tn|_U|W6)\b/g)].map(match => [match[1], module]));
          const hook = runInNewContext(`${patched};${name}`, imports);
          const result = hook({ hostId: "local" });
          assert.equal(result.isLoading, authMethod !== "apikey" && pending, file);
          if (nativeAccess) {
            assert.equal(result.serviceTierAccess, nativeAccess, "retain the native non-null object identity");
            assert.equal(result.serviceTierAccess.fast, false, file);
          } else {
            assert.deepEqual({ ...result.serviceTierAccess }, { fast: true, ultrafast: true }, file);
          }
          assert.equal(hook({ hostId: "local" }), result, "React memoization remains stable");
        }
      }
    }
  }
  assert.deepEqual(logs, []);
});

test("real model filter keeps hidden and restricted models while admitting visible catalog models", async () => {
  const { readFile } = await import("node:fs/promises");
  const { runInNewContext } = await import("node:vm");
  const { patch, logs } = await installPatch();
  const source = await readFile(new URL("./fixtures/codex-model-filter.js", import.meta.url), "utf8");
  const filter = runInNewContext(`${patch(source)};i`, { r: { eE: () => true } });
  const models = [
    { model: "visible", hidden: false, supportedReasoningEfforts: [] },
    { model: "hidden", hidden: true, supportedReasoningEfforts: [] },
    { model: "restricted", hidden: false, availableAccessPrograms: { cyber: ["cyber"] }, supportedReasoningEfforts: [] },
  ];
  const options = { availableModels: new Set(["hidden"]), enabledReasoningEfforts: new Set(), useHiddenModels: true, models };
  assert.deepEqual(Array.from(filter({ ...options, authMethod: "chatgpt" }).models, model => model.model), ["visible", "hidden", "restricted"]);
  assert.deepEqual(Array.from(filter({ ...options, authMethod: "apikey" }).models, model => model.model), ["visible"]);
  assert.deepEqual(logs, []);
});

test("real locale gate selects Chinese before the first render", async () => {
  const { readFile } = await import("node:fs/promises");
  const { runInNewContext } = await import("node:vm");
  const { patch, logs } = await installPatch();
  const source = await readFile(new URL("./fixtures/codex-locale.js", import.meta.url), "utf8");
  const patched = patch(source);
  assert.equal(typeof patched, "string");
  Function(patched);
  const prefix = patched.slice(0, patched.indexOf("e:{"));
  const resolve = runInNewContext(`${prefix}return{enabled:M,source:L,override:P}};I`, {
    i: { c: () => [] }, s: { gh() {}, Ul: () => ({ data: { ideLocale: "en-US", systemLocale: "en-US" } }) },
    d: {}, m: {}, p: { Ou: () => ({ get: (_key, fallback) => fallback }) }, g: { sd: () => false },
  });
  assert.deepEqual({ ...resolve({}) }, { enabled: true, source: "SYSTEM", override: "zh-CN" });
  assert.deepEqual(logs, []);
});

test("rspack stylesheet assets rewrite data-state :has() rules without touching unrelated css", async () => {
  const { logs, patch } = await installPatch();
  const mainCss = [
    ".group-has-\\[\\[data-state\\=open\\]\\]\\:opacity-100:is(:where(.group):has([data-state=open]) *){opacity:1}",
    ".group-has-\\[\\[data-state\\=open\\]\\]\\/project-source\\:opacity-100:is(:where(.group\\/project-source):has([data-state=open]) *){opacity:1}",
    ".group-has-\\[\\[aria-expanded\\=true\\]\\,\\[data-state\\=open\\]\\]\\:opacity-100:is(:where(.group):has([aria-expanded=true],[data-state=open]) *){opacity:1}",
    ".has-\\[\\[data-state\\=open\\]\\]\\:opacity-100:has([data-state=open]){opacity:1}",
    ".has-\\[button\\[data-state\\=open\\]\\]\\:opacity-100:has(:is(button[data-state=open])){opacity:1}",
  ].join("");
  const patchedMain = patch(mainCss, "app://-/assets/async/e77f816560c6.css");
  assert.ok(patchedMain, "hashed async stylesheet should be patched");
  assert.doesNotMatch(patchedMain, /:has\([^)]*data-state/);
  assert.match(patchedMain, /:where\(\.group\)\[data-codey-open-within\]/);
  assert.match(patchedMain, /:where\(\.group\\\/project-source\)\[data-codey-open-within\]/);
  assert.match(
    patchedMain,
    /:where\(\.group\):is\(:has\(\[aria-expanded=true\]\),\[data-codey-open-within\]\)/,
  );
  assert.match(patchedMain, /\.has-\\\[\\\[data-state\\=open\\\]\\\]\\:opacity-100\[data-codey-open-within\]/);
  assert.match(patchedMain, /\.has-\\\[button\\\[data-state\\=open\\\]\\\]\\:opacity-100\[data-codey-open-within\]/);
  assert.match(patchedMain, /:root\{--codey-css-open-state-has-patched:1;/);
  const meta = JSON.parse(decodeURIComponent(patchedMain.match(/--codey-open-within-classes\s*:\s*["']([^"']*)["']/)[1]));
  assert.deepEqual(meta, {
    d: [],
    a: ["group", "group/project-source", "has-[[data-state=open]]:opacity-100"],
    b: ["has-[button[data-state=open]]:opacity-100"],
  });
  assert.equal(
    patch(patchedMain, "app://-/assets/async/e77f816560c6.css"),
    null,
    "patched stylesheet is idempotent",
  );

  const notHasCss = ".a:not(:has([data-state=\"open\"])){opacity:1}.b:not(:has(:is(button[data-state='open']))){opacity:1}.c:not(:focus-within):not(:has( [ data-state = open ] )){opacity:1}";
  const patchedNotHas = patch(notHasCss, "app://-/assets/async/not-has-0123abcd.css");
  assert.ok(patchedNotHas);
  assert.match(
    patchedNotHas,
    /^\.a:not\(\[data-codey-open-within\]\)\{opacity:1\}\.b:not\(\[data-codey-open-within\]\)\{opacity:1\}\.c:not\(:focus-within\):not\(\[data-codey-open-within\]\)\{opacity:1\}\n/,
  );

  const cardCss = ":where(.card-ineZLT):has(>[data-state=open]),:where(.card-ineZLT>*):has(>[data-state=open]){opacity:1!important}";
  const patchedCard = patch(cardCss, "app://-/assets/async/166572aa20c2.css");
  assert.ok(patchedCard);
  assert.doesNotMatch(patchedCard, /:has\([^)]*data-state/);
  assert.match(
    patchedCard,
    /:where\(\.card-ineZLT\)\[data-codey-open-within\],:where\(\.card-ineZLT>\*\)\[data-codey-open-within\]/,
  );

  assert.equal(
    patch(".plain{color:red}[data-state=open]{opacity:1}", "app://-/assets/async/9012f383f623.css"),
    null,
    "stylesheets without :has(...data-state...) pass through unchanged",
  );
  assert.equal(
    patch(mainCss, "app://-/assets/unhashed.css"),
    null,
    "unhashed css urls are ignored",
  );
  assert.deepEqual(logs, []);
});

test("rspack 26.1120 patches fix breadcrumb ResizeObserver loop, turn-diff telemetry, customAvatars slimming, paste cap, project sort, Bluetooth dictation, browser sidebar disposal, and question auto-resolve", async () => {
  const { logs, patch } = await installPatch();
  const mainChunkUrl = "app://-/assets/async/49792.d8d33ace73.js";

  // (a) File breadcrumb ResizeObserver subpixel guard + post-recovery showRoot (#62669)
  const breadcrumbSource = [
    'const label="review.fileSource.breadcrumb.ariaLabel";',
    "function compute(avail,trailWidths,ellipsisW,sepW,zoom){",
    "let e={currentCSSZoom:zoom,style:{paddingInlineEnd:\"\"}};",
    "let state={first:0,showRoot:!1,empty:!1};",
    "let i=10,a=avail,s=[...trailWidths,ellipsisW,sepW],[o,l]=s.splice(-2),u=s.at(-1)??0,d=a<Math.min(u,l),c=a<s.reduce((x,y)=>x+y,0)?s.length-1:0,p=a-u-o,h=c>0&&p>=0;for(;c>0&&p>=Math.min(s[c-1],o+l);)c-=1,p-=s[c];let f=`${i/(e.currentCSSZoom||1)}px`;e.style.paddingInlineEnd!==f&&(e.style.paddingInlineEnd=f),(t=>{state=t(state)})(e=>e.first===c&&e.showRoot===h&&e.empty===d?e:{first:c,showRoot:h,empty:d});",
    "return state}",
  ].join("");
  const patchedBreadcrumb = patch(breadcrumbSource, mainChunkUrl);
  assert.ok(patchedBreadcrumb?.includes("/*codey-breadcrumb-subpixel-guard*/"));
  assert.equal(patch(patchedBreadcrumb, mainChunkUrl), null);
  const computeBreadcrumb = Function(`${patchedBreadcrumb};return compute`)();
  assert.deepEqual(
    computeBreadcrumb(99.8, [40, 60], 12, 8, 1),
    { first: 0, showRoot: false, empty: false },
    "0.2px subpixel rounding difference does not trigger false overflow",
  );
  assert.deepEqual(
    computeBreadcrumb(84, [40, 45], 12, 8, 1),
    { first: 0, showRoot: false, empty: false },
    "when recovery loop restores all segments (c===0), showRoot must be false",
  );
  assert.deepEqual(
    computeBreadcrumb(70, [35, 30, 30], 12, 8, 1),
    { first: 1, showRoot: false, empty: false },
    "when restored segment borrows ellipsis space (p < 0), showRoot must turn off to prevent overflow",
  );
  assert.deepEqual(
    computeBreadcrumb(75, [35, 30, 30], 12, 8, 1),
    { first: 1, showRoot: true, empty: false },
    "genuinely truncated path with room for ellipsis displays showRoot",
  );

  // (c) Turn diff analytics full-repo Git snapshot short-circuit (#54955)
  const turnDiffSource = [
    "async function runTurnDiff(gitReq,visStart,visDone,analytics,retain){",
    'let ctx={capture:async function(e,t,n,r,i,a){try{return await (0,gitReq.V)("git").request({method:"turn-diff-capture-start",params:{baseTurnId:i,checkpointKey:r,cwd:n,hostConfig:t,operationSource:"turn_diff_analytics",turnId:a}})}catch(e){return console.warn("Failed to start turn diff analytics capture",{safe:{},sensitive:{error:e}}),null}}(1,2,"/repo","k","b","t1"),visualizationSnapshot:(async function(e,t){return await visStart()})(1,2).catch(e=>(console.warn("Failed to start visualization turn diff snapshot",{safe:{},sensitive:{error:e}}),null))};',
    'let[u,c]=await Promise.all([ctx.capture,ctx.visualizationSnapshot]);let[p,h]=await Promise.all([(0,gitReq.V)("git").request({method:"turn-diff-capture-complete",params:{capture:u??"forced",hostConfig:2,operationSource:"turn_diff_analytics",retainCheckpoint:retain()}}),null==c||!retain()?null:(async function(e,t,n=null,r){return await visDone()})(1,c).catch(e=>(console.warn("Failed to complete visualization turn diff snapshot",{safe:{},sensitive:{error:e}}),null))]);if(!retain())return"not-retained";if("error"===p.diff.type)return analytics();return"sent"}',
  ].join("");
  const patchedTurnDiff = patch(turnDiffSource, mainChunkUrl);
  assert.ok(patchedTurnDiff?.includes("/*codey-turn-diff-analytics-skip*/"));
  assert.ok(patchedTurnDiff?.includes("/*codey-turn-diff-complete-skip*/"));
  assert.equal(patch(patchedTurnDiff, mainChunkUrl), null);
  let gitCalls = 0;
  let visCalls = 0;
  const runTurnDiff = Function(`${patchedTurnDiff};return runTurnDiff`)();
  await runTurnDiff(
    { V: () => ({ request: async () => { gitCalls += 1; return { diff: { type: "ok" } }; } }) },
    async () => { visCalls += 1; return {}; },
    async () => { visCalls += 1; return "diff"; },
    () => { gitCalls += 1; },
    () => true,
  );
  assert.equal(gitCalls, 0);
  assert.equal(visCalls, 0);

  // (e) Paste attachment threshold 5,000 -> 500,000 chars (#25144)
  const pasteUrl = "app://-/assets/async/976185.d6427dfaa7.js";
  const pasteSource = 'const configPath="codex.localEnvironmentConfigPath",C={fo:4},I={g$:1},ts={i:0},T={RL:9};const exports={other:()=>5e3,faO:()=>501,foP:()=>C.fo,fp$:()=>20,before:()=>I.g$,renamedPasteLimit:()=>5e3,i0d:()=>ts.i,i9k:()=>T.RL,iFb:()=>100,next:()=>1};';
  const patchedPaste = patch(pasteSource, pasteUrl);
  assert.ok(patchedPaste?.includes("/*codey-paste-attachment-threshold*/5e5"));
  assert.equal(patch(patchedPaste, pasteUrl), null);
  assert.deepEqual(Function(`${patchedPaste};return [exports.other(), exports.renamedPasteLimit()]`)(), [5_000, 500_000]);

  // (f) Sidebar projectGroups updated_at recency sort (#31836)
  const projectSortSource = [
    "const k='SIDEBAR_PROJECT_THREAD_ORDERS',modeKey='chatgpt-work-flat-project-sidebar-mode-v2';",
    "function computeGroups(groups,recencyMap,U,x){",
    "const F=(key)=>recencyMap[key]??0,z=({getRecencyAt,items,sortMode})=>sortMode==='manual'?items.map(i=>i.key):[...items].sort((a,b)=>getRecencyAt(b.key)-getRecencyAt(a.key)).map(i=>i.key),R={vJ:(_old,next)=>next};",
    "let er=groups,ei=[];",
    'er=er.map(e=>{let t=z({getRecencyAt:F,items:e.threadKeys.map(k=>({key:k})),manualThreadIds:[],sortMode:U}),n=(0,R.vJ)(e.threadKeys,t);return n===e.threadKeys?e:{...e,threadKeys:n}}),"manual"===x&&(ei=[]);',
    "return{pinnedProjectThreadKeys:[],projectSortMode:U,projectGroups:er}}",
  ].join("");
  const patchedProjectSort = patch(projectSortSource, mainChunkUrl);
  assert.ok(patchedProjectSort?.includes("/*codey-project-groups-updated-sort*/"));
  assert.equal(patch(patchedProjectSort, mainChunkUrl), null);
  const computeGroups = Function(`${patchedProjectSort};return computeGroups`)();
  const sampleGroups = [
    { projectId: "old", threadKeys: ["t1"] },
    { projectId: "empty", threadKeys: [] },
    { projectId: "newest", threadKeys: ["t2", "t3"] },
  ];
  assert.deepEqual(
    computeGroups(sampleGroups, { t1: 100, t2: 50, t3: 900 }, "updated_at", "updated_at").projectGroups.map((g) => g.projectId),
    ["newest", "old", "empty"],
  );
  assert.deepEqual(
    computeGroups(sampleGroups, { t1: 100, t2: 50, t3: 900 }, "manual", "manual").projectGroups.map((g) => g.projectId),
    ["old", "empty", "newest"],
  );

  // (g.1) AirPods dictation clock=stopped fallback (#63267)
  const btUrl = "app://-/assets/async/919295.2d97f3afdf.js";
  const btSource = [
    'const msg="Microphone input ended";',
    "async function checkFrame(clockFn,E,e,T,t){",
    "let R=1,g=2,d=!1,o=clockFn,i,n={y:(p)=>p},p={signal:{}},f=()=>clockFn();",
    'if(R=g,g=R,d=!1,null!=o){let r=t;if(null==r)t=f(),d=!1;else if(e>=T){let[a,o]=await (0,n.y)(Promise.all([r,f()]),p.signal),s=a===o&&("recognized"===o||"hands_free"===o);d=s&&E>=3||"number"==typeof a&&"number"==typeof o&&o>a,i="number"==typeof o||"recognized"===o?o:void 0,t=Promise.resolve(o),s||(E=0),d||(T=e+50)}else d=!1}let A=E>0?"bluetooth_signal_ready":"bluetooth_silence_ready";return{d,E,A}}',
  ].join("");
  const patchedBt = patch(btSource, btUrl);
  assert.ok(patchedBt?.includes("/*codey-bluetooth-clock-stopped-guard*/"));
  assert.equal(patch(patchedBt, btUrl), null);
  const checkFrame = Function(`${patchedBt};return checkFrame`)();
  assert.equal((await checkFrame(async () => null, 3, 100, 0, Promise.resolve(null))).d, true, "clock=stopped (null) with 3 live signal frames resolves ready");
  assert.equal((await checkFrame(async () => null, 0, 100, 0, Promise.resolve(null))).d, false, "clock=stopped with pure silence still waits");
  assert.equal((await checkFrame(null, 3, 100, 0, null)).d, true, "missing native clock helper falls back to live frame streak");

  // (g.2) Conversation eviction disposes browser sidebar tabs (#61121)
  const disposeSource = [
    "class Sidebar{constructor(bus){this.removed=[];this.mediaRefreshed=0;bus.subscribe(\"browser-sidebar-destroy-webview\",()=>{})}removeConversationBrowserStateIfEmpty(e){this.ownerRoutePathsByConversation.delete(e)}removeConversationTabs(e){this.removed.push(e)}emitMediaChange(){this.mediaRefreshed+=1}}",
    'class Evictor{evictConversation(e,t){switch(t.reason){case"archive":case"archive-notification":break;case"delete":break;case"discard":break}}}',
  ].join("");
  const patchedDispose = patch(disposeSource, mainChunkUrl);
  assert.ok(patchedDispose?.includes("/*codey-browser-sidebar-dispose*/"));
  assert.equal(patch(patchedDispose, mainChunkUrl), null);
  try {
    const { Sidebar, Evictor } = Function(`${patchedDispose};return{Sidebar,Evictor}`)();
    const sidebar = new Sidebar({ subscribe() {} });
    const evictor = new Evictor();
    evictor.evictConversation("conv-del", { reason: "delete" });
    evictor.evictConversation("conv-arch", { reason: "archive" });
    evictor.evictConversation("conv-empty", { reason: "empty-thread" });
    assert.deepEqual(sidebar.removed, ["conv-del", "conv-arch"]);
    assert.equal(sidebar.mediaRefreshed, 2);
  } finally {
    delete globalThis.__codeyDisposeBrowserSidebarConversation;
  }

  // (g.3) AI question card autoResolve timeout snooze & state cap (#29702/#31651)
  const autoResolveSource = [
    "function mount(nh,tl,eY,t,atom){",
    "nh.appServices.owlBrowserCrashCounter.subscribe(()=>{});",
    "function applyBgXp(e,h,n){let r={conversationId:n.conversationId,hostId:h};switch(n.kind){case\"removed\":{let x=e.get(atom,r);x?.requestId===n.requestId&&e.set(atom,r,null);break}case\"updated\":e.set(atom,r,{requestId:n.requestId,resolutionState:n.resolutionState})}}",
    "tl.S=applyBgXp;",
    'return function handle(e){switch(e.type){case"request-user-input-auto-resolution-changed":if("timed-out"===e.change.kind){(0,eY.we)(t,{hostId:e.hostId,requestId:e.change.requestId},e.change.timeoutMs);break}(0,tl.S)(t,e.hostId,e.change),"removed"===e.change.kind&&(0,eY.cC)(t,{hostId:e.hostId,requestId:e.change.requestId});break;case"request-user-input-auto-resolution-snapshot":for(let{conversationId:n,requestId:r,resolutionState:i}of e.pendingRequests)(0,tl.S)(t,e.hostId,{kind:"updated",conversationId:n,requestId:r,resolutionState:i});break}}}',
  ].join("");
  const patchedAutoResolve = patch(autoResolveSource, mainChunkUrl);
  assert.ok(patchedAutoResolve?.includes("/*codey-user-input-auto-resolve-disable*/"));
  assert.equal(patch(patchedAutoResolve, mainChunkUrl), null);
  try {
    const snoozedCalls = [];
    const storeState = new Map();
    const store = {
      get: (_a, k) => storeState.get(`${k.hostId}:${k.conversationId}`) ?? null,
      set: (_a, k, v) => storeState.set(`${k.hostId}:${k.conversationId}`, v),
    };
    const handle = Function(`${patchedAutoResolve};return mount`)()(
      {
        appServices: {
          owlBrowserCrashCounter: { subscribe() { assert.equal(typeof this.subscribe, "function"); } },
          requestUserInputAutoResolution: { snooze: (arg) => snoozedCalls.push(arg) },
        },
      },
      {},
      { we() {}, cC() {} },
      store,
      "atom",
    );
    handle({
      type: "request-user-input-auto-resolution-changed",
      hostId: "local",
      change: {
        kind: "updated",
        conversationId: "conv-1",
        requestId: "req-1",
        resolutionState: { status: "scheduled", deadlineMs: 99999 },
      },
    });
    // Duplicate scheduled updates for the same request must not loop IPC snooze calls.
    handle({
      type: "request-user-input-auto-resolution-changed",
      hostId: "local",
      change: {
        kind: "updated",
        conversationId: "conv-1",
        requestId: "req-1",
        resolutionState: { status: "scheduled", deadlineMs: 99999 },
      },
    });
    assert.deepEqual(snoozedCalls, [{ conversationId: "conv-1", hostId: "local", requestId: "req-1" }]);
    assert.deepEqual(storeState.get("local:conv-1"), {
      requestId: "req-1",
      resolutionState: { status: "snoozed" },
    });
    handle({
      type: "request-user-input-auto-resolution-snapshot",
      hostId: "local",
      pendingRequests: [
        { conversationId: "conv-1", requestId: "req-1", resolutionState: { status: "scheduled" } },
        { conversationId: "conv-2", requestId: "req-2", resolutionState: { status: "scheduled" } },
      ],
    });
    assert.equal(snoozedCalls.length, 2);
    assert.deepEqual(snoozedCalls[1], { conversationId: "conv-2", hostId: "local", requestId: "req-2" });
    assert.deepEqual(storeState.get("local:conv-2"), {
      requestId: "req-2",
      resolutionState: { status: "snoozed" },
    });
  } finally {
    delete globalThis.__codeyAppServices;
    delete globalThis.__codeySnoozedInputRequests;
  }

  assert.deepEqual(logs, []);

  // (d) Slim pet customAvatars.load() short-circuit (#61498)
  const avatarsSource =
    'function buildQuery(r,i,a,s){let o=["custom-avatars"];return r(a,()=>({queryKey:o,queryFn:()=>i.appServices.customAvatars.load(),enabled:!0,networkMode:"always",refetchOnMount:!1,refetchOnWindowFocus:!1,staleTime:s}))}';
  assert.equal(patch(avatarsSource, mainChunkUrl), null);
  const slim = await installPatch({ disablePet: true });
  const patchedAvatars = slim.patch(avatarsSource, mainChunkUrl);
  assert.ok(patchedAvatars?.includes("/*codey-custom-avatars-slim-skip*/"));
  assert.equal(slim.patch(patchedAvatars, mainChunkUrl), null);
  let rpcLoads = 0;
  const queryDef = Function(`${patchedAvatars};return buildQuery`)()(
    (_atom, factory) => factory(),
    { appServices: { customAvatars: { load: async () => { rpcLoads += 1; return [{ id: "custom:1" }]; } } } },
    null,
    Infinity,
  );
  assert.deepEqual(await queryDef.queryFn(), []);
  assert.equal(rpcLoads, 0);
  assert.deepEqual(slim.logs, []);
});

test("rspack 26.1204 Ultra reasoning and hosted model/list gates work without isCustomModelProvider", async () => {
  const { logs, patch } = await installPatch();
  const url = "app://-/assets/async/130707.947216d3b0.js";
  const source = [
    'const q=({additionalAvailableModels:e,authMethod:t,enabledReasoningEfforts:n,hostId:r,includeUltraReasoningEffort:o=!0,limit:l,teamCatalog:a,conversationId:d},{get:m,queryClient:p,scope:h})=>{',
    'let{data:g}=m(S.I2,r,{enabled:!1}),w=null==g?null:(0,f.Y$)(g.config),M=null==d||null!=a?void 0:d.provider,T=null==M&&(0,f.cc)(w),L="string"==typeof w?.model_catalog_json?w.model_catalog_json:null,z=o&&m(j.JW,"1186680773");',
    'return{queryKey:["models","list",r],queryFn:async({queryKey:e,signal:t})=>{',
    'let o=(0,s.V)(h,r),i=[],a=null;',
    'do{t.throwIfAborted();let e=await o.sendRequest("model/list",{modelProvider:M,includeHidden:!0,cursor:a,limit:l??100},{priority:"interactive"});',
    'if(null!=l)return e;i.push(...e.data),a=e.nextCursor}while(null!=a)return{data:i,nextCursor:null}},',
    'select:({data:n,isTeamCatalog:r=!1})=>({includeUltraReasoningEffort:z,models:n,isTeamCatalog:r})}};',
  ].join("");
  const patched = patch(source, url);
  assert.ok(patched?.includes("/*codey:third-party Ultra reasoning*/"));
  assert.ok(patched?.includes("/*codey-hosted-model-list*/"));
  assert.equal(patch(patched, url), null, "26.1204 model/list + ultra patch is idempotent");
  assert.deepEqual(logs, []);

  const rewrites = [];
  globalThis.__codeyModelWhitelistPatch = {
    rewriteIncomingResult: (method, value, hostId) => {
      rewrites.push({ method, hostId, count: value.data.length });
      return { ...value, data: value.data.map((entry) => ({ ...entry, displayName: `[custom] ${entry.model}` })) };
    },
  };
  let pages = [{ data: [{ model: "gpt-6.2-sol", displayName: "GPT-6.2-Sol" }], nextCursor: null }];
  const makeQuery = Function("S", "f", "j", "s", `${patched};return q`)(
    { I2: "cfgAtom" },
    { Y$: (cfg) => cfg, cc: (cfg) => Boolean(cfg?.custom) },
    { JW: "gate" },
    { V: () => ({ sendRequest: async () => pages.shift() }) },
  );
  const makeGet = ({ customCfg = false, gateVal = false } = {}) => (atom) =>
    atom === "cfgAtom" ? { data: { config: { custom: customCfg } } } : gateVal;

  assert.equal(
    makeQuery({ hostId: "local", includeUltraReasoningEffort: true, teamCatalog: null, conversationId: { provider: "custom-provider" } }, { get: makeGet() }).select({ data: [] }).includeUltraReasoningEffort,
    true,
    "thread custom modelProvider unlocks Ultra",
  );
  assert.equal(
    makeQuery({ hostId: "local", includeUltraReasoningEffort: true, teamCatalog: null, conversationId: null }, { get: makeGet({ customCfg: true }) }).select({ data: [] }).includeUltraReasoningEffort,
    true,
    "config custom provider unlocks Ultra",
  );
  assert.equal(
    makeQuery({ hostId: "local", includeUltraReasoningEffort: true, teamCatalog: null, conversationId: null }, { get: makeGet({ customCfg: false, gateVal: false }) }).select({ data: [] }).includeUltraReasoningEffort,
    false,
    "official provider still obeys Statsig gate",
  );
  assert.equal(
    makeQuery({ hostId: "local", includeUltraReasoningEffort: false, teamCatalog: null, conversationId: { provider: "custom-provider" } }, { get: makeGet({ customCfg: true, gateVal: true }) }).select({ data: [] }).includeUltraReasoningEffort,
    false,
    "explicit includeUltraReasoningEffort=false is respected",
  );

  const signal = { throwIfAborted() {} };
  const localRes = await makeQuery({ hostId: "local", limit: null, teamCatalog: null, conversationId: null }, { get: makeGet() }).queryFn({ queryKey: ["models", "list"], signal });
  assert.deepEqual(localRes.data.map((m) => m.displayName), ["[custom] gpt-6.2-sol"]);

  pages = [{ data: [{ model: "gpt-6.2-sol", displayName: "GPT-6.2-Sol" }], nextCursor: null }];
  const teamRes = await makeQuery({ hostId: "local", limit: 100, teamCatalog: "team-1", conversationId: null }, { get: makeGet() }).queryFn({ queryKey: ["models", "list"], signal });
  assert.deepEqual(teamRes.data.map((m) => m.displayName), ["GPT-6.2-Sol"], "teamCatalog skips rewrite");
  assert.equal(rewrites.length, 1);
  assert.deepEqual(logs, []);
});
test("rspack breadcrumbs keep both newer layouts stable at subpixel boundaries", async () => {
  const { logs, patch } = await installPatch();
  const mainChunkUrl = chunkUrl;
  // (a) File breadcrumb ResizeObserver subpixel guard + post-recovery showRoot (#62669)
  const breadcrumbSource = [
    'const label="review.fileSource.breadcrumb.ariaLabel";',
    "function compute(avail,trailWidths,ellipsisW,sepW,zoom){",
    'let props=new Map(),e={currentCSSZoom:zoom,style:{getPropertyValue:k=>props.get(k)??"",setProperty:(k,v)=>props.set(k,v)}};',
    "let state={first:0,showRoot:!1,empty:!1};",
    'let d=avail,s=[...trailWidths,ellipsisW,sepW],[o,l]=s.splice(-2),u=s.at(-1)??0,p=s.reduce((x,y)=>x+y,0),f=d<Math.min(u,l),c=d+.01<p?s.length-1:0,g=d-u-o,h=c>0&&g>=0;for(;c>0&&g>=Math.min(s[c-1],o+l);)c-=1,g-=s[c];let v=s.slice(c).reduce((x,y)=>x+y,0),w=`${v/(e.currentCSSZoom||1)}px`;e.style.getPropertyValue("--path-width")!==w&&e.style.setProperty("--path-width",w),(t=>{state=t(state)})(e=>e.first===c&&e.showRoot===h&&e.empty===f?e:{first:c,showRoot:h,empty:f});',
    "return state}",
  ].join("");
  const patchedBreadcrumb = patch(breadcrumbSource, mainChunkUrl);
  assert.ok(patchedBreadcrumb?.includes("/*codey-breadcrumb-subpixel-guard*/"));
  assert.equal(patch(patchedBreadcrumb, mainChunkUrl), null);
  const computeBreadcrumb = Function(`${patchedBreadcrumb};return compute`)();
  assert.deepEqual(
    computeBreadcrumb(99.7, [40, 60], 12, 8, 1),
    { first: 0, showRoot: false, empty: false },
    "0.3px subpixel rounding difference does not trigger false overflow",
  );
  assert.deepEqual(
    computeBreadcrumb(84, [40, 45], 12, 8, 1),
    { first: 0, showRoot: false, empty: false },
    "when recovery loop restores all segments (c===0), showRoot must be false",
  );
  assert.deepEqual(
    computeBreadcrumb(70, [35, 30, 30], 12, 8, 1),
    { first: 1, showRoot: false, empty: false },
    "when restored segment borrows ellipsis space (g < 0), showRoot must turn off to prevent overflow",
  );
  assert.deepEqual(
    computeBreadcrumb(75, [35, 30, 30], 12, 8, 1),
    { first: 1, showRoot: true, empty: false },
    "genuinely truncated path with room for ellipsis displays showRoot",
  );

  // (a.3) 26.1204 CSS-grid file breadcrumb layout (#62669)
  const gridBreadcrumbSource = [
    'const label="review.fileSource.breadcrumb.ariaLabel";',
    "function compute(avail,trailWidths,ellipsisW,sepW,zoom){",
    'let props=new Map(),n={style:{getPropertyValue:k=>props.get(k)??"",setProperty:(k,v)=>props.set(k,v)}},t={currentCSSZoom:zoom},Q=(x,y)=>x+y;',
    'let a=ellipsisW,s=sepW,o=[...trailWidths],u=0,d=avail,c=o.at(-1)??0,p=o.reduce(Q,0),h=d+.01<p,f=d+.01<Math.min(p,a),g=h&&d+.01>=Math.min(c,a)+s,_=h?g?s:a:0,I=h?o.length-1:0,v=d-c-_+.01;for(;I>0&&v>=Math.min(o[I-1],s);)I-=1,v-=o[I];let y=o.slice(I).reduce(Q,_);let E=`${p+u+.01}px`;n.style.getPropertyValue("--path-width")!==E&&n.style.setProperty("--path-width",E);',
    "return{first:I,collapsed:h,showSeparator:g,empty:f,suffixWidth:y}}",
  ].join("");
  const patchedGridBreadcrumb = patch(gridBreadcrumbSource, mainChunkUrl);
  assert.ok(patchedGridBreadcrumb?.includes("/*codey-breadcrumb-subpixel-guard*/"));
  assert.equal(patch(patchedGridBreadcrumb, mainChunkUrl), null);
  new vm.Script(patchedGridBreadcrumb);
  const computeGridBreadcrumb = Function(`${patchedGridBreadcrumb};return compute`)();
  assert.deepEqual(
    computeGridBreadcrumb(99.7, [40, 60], 12, 20, 1),
    { first: 0, collapsed: false, showSeparator: false, empty: false, suffixWidth: 100 },
    "26.1204 0.3px subpixel rounding difference does not trigger false collapse",
  );
  const overflowGrid = computeGridBreadcrumb(85, [40, 60], 12, 20, 1);
  assert.equal(overflowGrid.collapsed, true, "26.1204 genuine overflow still collapses");
  assert.equal(overflowGrid.first, 1);
  assert.deepEqual(logs, []);
});

test("rspack 26.1204 sidebar sorts recent projects and retains manual ordering", async () => {
  const { logs, patch } = await installPatch();
  const mainChunkUrl = chunkUrl;
  // (f.2) 26.1204 hoisted-helper let-declarator sidebar projectGroups updated_at sort (#31836)
  const projectSort261204Source = [
    'const U_KEY="chatgpt-work-flat-project-sidebar-mode-v2",ORDER_KEY="SIDEBAR_PROJECT_THREAD_ORDERS";',
    "function buildSidebar261204({groups:V,recencyByKey,projectSortMode:C,mode:K}){",
    "const O=e=>recencyByKey[e]??0;",
    "const Z=new Map(Object.keys(recencyByKey).map(k=>[k,{key:k}]));",
    "const ee=(items,getAt)=>[...items].sort((a,b)=>getAt(b.key)-getAt(a.key));",
    "const et=(items)=>items;",
    "const R={vJ:(prev,next)=>next};",
    'let er={},ei=e=>(function({getRecencyAt:e,items:t,manualThreadIds:n,sortMode:r}){return"manual"===r?et(t,n).map(e=>e.key):ee(t,e).map(e=>e.key)})({getRecencyAt:O,items:e.threadKeys.flatMap(e=>{let t=Z.get(e);return null==t?[]:[t]}),manualThreadIds:er?.[e.projectId]?.threadIds??[],sortMode:C}),ea=V.map(e=>{let t=(0,R.vJ)(e.threadKeys,ei(e));return t===e.threadKeys?e:{...e,threadKeys:t}}),es="connection"===K?[]:void 0;',
    "return{connectionGroups:es,projectGroups:ea}}",
  ].join("");
  const patchedProjectSort261204 = patch(projectSort261204Source, mainChunkUrl);
  assert.ok(patchedProjectSort261204?.includes("/*codey-project-groups-updated-sort*/"));
  assert.equal(patch(patchedProjectSort261204, mainChunkUrl), null);
  new vm.Script(patchedProjectSort261204);
  const buildSidebar261204 = Function(`${patchedProjectSort261204};return buildSidebar261204`)();
  const sampleGroups = [
    { projectId: "older", threadKeys: ["t-old"] },
    { projectId: "empty-a", threadKeys: [] },
    { projectId: "newest", threadKeys: ["t-mid", "t-latest"] },
    { projectId: "empty-b", threadKeys: [] },
  ];
  const recencyByKey = { "t-old": 100, "t-mid": 250, "t-latest": 900 };
  const updated261204 = buildSidebar261204({
    groups: sampleGroups,
    recencyByKey,
    projectSortMode: "updated_at",
    mode: "project",
  });
  assert.deepEqual(
    updated261204.projectGroups.map((g) => g.projectId),
    ["newest", "older", "empty-a", "empty-b"],
  );
  assert.deepEqual(updated261204.projectGroups[0].threadKeys, ["t-latest", "t-mid"]);
  const manual261204 = buildSidebar261204({
    groups: sampleGroups,
    recencyByKey,
    projectSortMode: "manual",
    mode: "project",
  });
  assert.deepEqual(
    manual261204.projectGroups.map((g) => g.projectId),
    ["older", "empty-a", "newest", "empty-b"],
  );
  assert.deepEqual(logs, []);
});

test("rspack durable hosts probe LSP only while connected", async () => {
  const { logs, patch } = await installPatch();
  const mainChunkUrl = chunkUrl;
  // (g.1b) Disconnected durable host LSP configured languages skip (#65144)
  const skipToken = Symbol("skipToken");
  const lspSource = [
    "function createLspQuery(r,a,o,l){",
    'return(e,{get:t})=>{let n=l.appServices?.lsp,i=t(a.kA,e),s="connected"!==t(i.state$)&&((0,o.C)(e)||t(i.error$)?.code!=="login-required")?{offline:t(i.disconnectCount$)}:{connected:t(i.revision$)};return{queryKey:["lsp-configured-languages",e,s],queryFn:null==n?r.hT:()=>n.configuredLanguageIds(e),staleTime:1/0}}}',
  ].join("");
  const patchedLsp = patch(lspSource, mainChunkUrl);
  assert.ok(patchedLsp?.includes("/*codey-lsp-durable-host-skip*/"));
  assert.equal(patch(patchedLsp, mainChunkUrl), null);
  new vm.Script(patchedLsp);
  const lspProbes = [];
  const createLspQuery = Function(`${patchedLsp};return createLspQuery`)();
  const buildLspQuery = createLspQuery(
    { hT: skipToken },
    { kA: "connAtom" },
    { C: (host) => host === "durable" || host.startsWith("durable:") },
    { appServices: { lsp: { configuredLanguageIds: async (host) => { lspProbes.push(host); return host.startsWith("durable") ? ["latex"] : ["typescript"]; } } } },
  );
  let disconnectReads = 0;
  const makeGetter = (records) => (atom, host) => {
    if (atom === "connAtom") return records[host];
    if (atom && typeof atom === "object" && "disconnect" in atom) {
      disconnectReads += 1;
      return atom.disconnect;
    }
    return atom;
  };
  const offlineDurable = buildLspQuery("durable", {
    get: makeGetter({
      durable: { state$: "disconnected", error$: { code: "auth" }, disconnectCount$: { disconnect: 9 }, revision$: 0 },
    }),
  });
  assert.deepEqual(offlineDurable.queryKey, ["lsp-configured-languages", "durable", "offline"]);
  assert.equal(offlineDurable.staleTime, Infinity);
  assert.deepEqual(await offlineDurable.queryFn(), []);
  assert.equal(disconnectReads, 0, "disconnected durable host must not subscribe to disconnectCount$");
  assert.deepEqual(lspProbes, []);

  const connectedDurable = buildLspQuery("durable", {
    get: makeGetter({
      durable: { state$: "connected", error$: null, disconnectCount$: { disconnect: 9 }, revision$: 3 },
    }),
  });
  assert.deepEqual(connectedDurable.queryKey, ["lsp-configured-languages", "durable", { connected: 3 }]);
  assert.deepEqual(await connectedDurable.queryFn(), ["latex"]);
  assert.equal(disconnectReads, 0);
  assert.deepEqual(lspProbes, ["durable"]);

  const offlineLocal = buildLspQuery("local", {
    get: makeGetter({
      local: { state$: "disconnected", error$: null, disconnectCount$: { disconnect: 2 }, revision$: 1 },
    }),
  });
  assert.deepEqual(offlineLocal.queryKey, ["lsp-configured-languages", "local", { offline: 2 }]);
  assert.deepEqual(await offlineLocal.queryFn(), ["typescript"]);
  assert.equal(disconnectReads, 1);

  const connectedLocal = buildLspQuery("local", {
    get: makeGetter({
      local: { state$: "connected", error$: null, disconnectCount$: { disconnect: 2 }, revision$: 5 },
    }),
  });
  assert.deepEqual(connectedLocal.queryKey, ["lsp-configured-languages", "local", { connected: 5 }]);
  assert.deepEqual(await connectedLocal.queryFn(), ["typescript"]);
  assert.deepEqual(lspProbes, ["durable", "local", "local"]);

  const buildNoLspQuery = createLspQuery(
    { hT: skipToken },
    { kA: "connAtom" },
    { C: (host) => host === "durable" },
    { appServices: { lsp: null } },
  );
  const noLspDurable = buildNoLspQuery("durable", {
    get: makeGetter({
      durable: { state$: "disconnected", error$: null, disconnectCount$: { disconnect: 1 }, revision$: 0 },
    }),
  });
  assert.equal(noLspDurable.queryFn, skipToken, "missing lsp service preserves skipToken");
  assert.deepEqual(logs, []);
});

test("rspack streaming messages without a phase stay expanded until the turn ends", async () => {
  const { logs, patch } = await installPatch();
  const mainChunkUrl = chunkUrl;
  // (g.1c) In-progress null-phase worked-for and collapse guards (#65908)
  const workedSource = [
    'const KIND="worked-for";',
    "function splitIdx(e,t,n){",
    "let meta={workedCompletedAtMs:1,finalAssistantStartedAtMs:0,kind:KIND};",
    'if("in_progress"===e){for(let i=0,r;i<t.length;i++)if(r=t[i],"assistant"===r.type&&("final_answer"===r.phase||i===t.length-1&&null==r.phase&&!(0,n.X)(r)))return i;return t.length}',
    "return meta.finalAssistantStartedAtMs}",
  ].join("");
  const patchedWorked = patch(workedSource, mainChunkUrl);
  assert.ok(patchedWorked?.includes("/*codey-inprogress-null-phase-worked-guard*/"));
  assert.equal(patch(patchedWorked, mainChunkUrl), null);
  new vm.Script(patchedWorked);
  const splitIdx = Function(`${patchedWorked};return splitIdx`)();
  assert.equal(
    splitIdx("in_progress", [{ type: "assistant", phase: null }], { X: () => false }),
    1,
    "in-progress null-phase message must not trigger premature worked-for split",
  );
  assert.equal(
    splitIdx("in_progress", [{ type: "assistant", phase: "final_answer" }], { X: () => false }),
    0,
    "explicit final_answer phase still splits while in progress",
  );
  assert.equal(
    splitIdx("completed", [{ type: "assistant", phase: null }], { X: () => false }),
    0,
    "completed turn falls through normally",
  );

  const collapseSource = [
    "function shouldCollapse({isTurnInProgress:e,assistantItem:t,hasSteps:n}){",
    'let r=Boolean(t?.phase==="final_answer"),i=(r||n&&t?.phase==null&&t?.delivery!=="async"&&t?.requestUserInputAsync==null)&&!0;',
    "return i}",
  ].join("");
  const patchedCollapse = patch(collapseSource, mainChunkUrl);
  assert.ok(patchedCollapse?.includes("/*codey-inprogress-null-phase-collapse-guard*/"));
  assert.equal(patch(patchedCollapse, mainChunkUrl), null);
  new vm.Script(patchedCollapse);
  const shouldCollapse = Function(`${patchedCollapse};return shouldCollapse`)();
  assert.equal(
    shouldCollapse({ isTurnInProgress: true, assistantItem: { phase: null, delivery: "sync", requestUserInputAsync: null }, hasSteps: true }),
    false,
    "in-progress null-phase message must not collapse prematurely",
  );
  assert.equal(
    shouldCollapse({ isTurnInProgress: false, assistantItem: { phase: null, delivery: "sync", requestUserInputAsync: null }, hasSteps: true }),
    true,
    "completed turn with null-phase message collapses normally",
  );
  assert.equal(
    shouldCollapse({ isTurnInProgress: true, assistantItem: { phase: "final_answer", delivery: "sync", requestUserInputAsync: null }, hasSteps: true }),
    true,
    "explicit final_answer message still collapses during turn",
  );
  assert.deepEqual(logs, []);
});

test("rspack active conversations keep marking new replies read", async () => {
  const { logs, patch } = await installPatch();
  // (g.4) Active ChatGPT conversation reactive mark-read guard (#66663)
  const activeMarkReadUrl = "app://-/assets/async/282069.dc269f3623.js";
  const activeMarkReadSource = [
    "function createMarkReadEffect(o,a,c,u,d,h){",
    "return function mount(y,f,v){",
    "let marker={isTranscriptVisible:v,dismiss:()=>y.get(h.m)?.dismissCurrent()};",
    "if(!v)return()=>{};",
    'let e=y.watch(e=>{let{get:t}=e,n=!0===t(o.$O);if((0,d.q)(y,f,n),!n)return;let r=!1;return y.watch(e=>{let{get:t}=e;if(r)return;let n=t(d.jS,f);null!=n&&"tpp"!==t(d.uh,f)&&null!=t(c.chatGptConversationQueryById$,n).data&&(r=!0,null==y.get(a.sx,f)&&(0,u.L4)(y,n).catch(()=>{r=!1}))})});',
    "return()=>{e(),(0,d.q)(y,f,!1)}}}",
  ].join("");
  const patchedMarkRead = patch(activeMarkReadSource, activeMarkReadUrl);
  assert.ok(patchedMarkRead?.includes("/*codey-active-chat-mark-read*/"));
  assert.equal(patch(patchedMarkRead, activeMarkReadUrl), null, "#66663 patch is idempotent");
  new vm.Script(patchedMarkRead);

  const createReactiveScope = (initialState) => {
    const state = new Map(Object.entries(initialState));
    const watchers = new Set();
    const keyOf = (atom, key) => (key === undefined ? String(atom) : `${String(atom)}:${String(key)}`);
    const get = (atom, key) => state.get(keyOf(atom, key));
    const runWatcher = (entry) => {
      if (entry.disposed) return;
      if (typeof entry.childCleanup === "function") {
        entry.childCleanup();
        entry.childCleanup = null;
      }
      const deps = new Set();
      entry.deps = deps;
      const trackedGet = (atom, key) => {
        const k = keyOf(atom, key);
        deps.add(k);
        return state.get(k);
      };
      const nextCleanup = entry.fn({ get: trackedGet });
      if (typeof nextCleanup === "function") entry.childCleanup = nextCleanup;
    };
    const watch = (fn) => {
      const entry = { fn, disposed: false, childCleanup: null, deps: new Set() };
      watchers.add(entry);
      runWatcher(entry);
      return () => {
        entry.disposed = true;
        if (typeof entry.childCleanup === "function") entry.childCleanup();
        entry.childCleanup = null;
        watchers.delete(entry);
      };
    };
    const set = (atom, key, value) => {
      const k = keyOf(atom, key);
      if (state.get(k) === value) return;
      state.set(k, value);
      for (const entry of [...watchers]) {
        if (!entry.disposed && entry.deps.has(k)) runWatcher(entry);
      }
    };
    return { get, set, watch };
  };
  const flushMicrotasks = async () => {
    await Promise.resolve();
    await Promise.resolve();
  };

  const createMarkReadEffect = Function(`${patchedMarkRead};return createMarkReadEffect`)();
  const focusCalls = [];
  const markReadCalls = [];
  let markReadImpl = async () => {};
  const oMod = { $O: "focused" };
  const aMod = { sx: "manualUnread" };
  const cMod = { chatGptConversationQueryById$: "convQuery" };
  const uMod = { L4: (scope, id) => { markReadCalls.push(id); return markReadImpl(scope, id); } };
  const dMod = {
    jS: "serverId",
    uh: "origin",
    oZ: "localUnread",
    r4: "asyncStatus",
    F1: "turnState",
    Od: "currentNode",
    QN: (s) => s === "streaming" || s === "active-async-turn" || s === "active-tpp-turn",
    q: (_scope, id, active) => { focusCalls.push([id, active]); },
  };
  const hMod = { m: "toast" };
  const mountMarkRead = createMarkReadEffect(oMod, aMod, cMod, uMod, dMod, hMod);

  // 1) Active chat: open once, ignore streaming, clear on reply completion and delayed unread flip without duplicate calls.
  const chatScope = createReactiveScope({
    focused: true,
    "serverId:conv-1": "srv-1",
    "origin:conv-1": null,
    "localUnread:conv-1": false,
    "asyncStatus:conv-1": null,
    "turnState:conv-1": "idle",
    "currentNode:conv-1": "m1",
    "manualUnread:conv-1": null,
    "convQuery:srv-1": { data: { id: "srv-1" } },
  });
  markReadImpl = async (scope) => {
    scope.set("localUnread", "conv-1", false);
    scope.set("asyncStatus", "conv-1", null);
  };
  const unmountChat = mountMarkRead(chatScope, "conv-1", true);
  await flushMicrotasks();
  assert.deepEqual(markReadCalls, ["srv-1"], "initial open marks read once");

  chatScope.set("turnState", "conv-1", "streaming");
  chatScope.set("currentNode", "conv-1", "m2-delta");
  await flushMicrotasks();
  assert.equal(markReadCalls.length, 1, "streaming tokens do not spam markRead");

  chatScope.set("currentNode", "conv-1", "m2");
  chatScope.set("turnState", "conv-1", "idle");
  await flushMicrotasks();
  assert.deepEqual(markReadCalls, ["srv-1", "srv-1"], "reply completion marks active focused chat read");

  chatScope.set("asyncStatus", "conv-1", "unread");
  await flushMicrotasks();
  assert.equal(markReadCalls.length, 3, "delayed unread flip clears active chat once without re-triggering on clear");

  // Manual unread suppresses auto markRead until cleared.
  chatScope.set("manualUnread", "conv-1", { clear() {} });
  chatScope.set("asyncStatus", "conv-1", "unread");
  await flushMicrotasks();
  assert.equal(markReadCalls.length, 3, "manual unread blocks auto markRead");
  chatScope.set("manualUnread", "conv-1", null);
  await flushMicrotasks();
  assert.equal(markReadCalls.length, 4, "clearing manual unread resumes auto markRead");

  // Offline rejection must not loop infinitely.
  markReadImpl = async () => { throw Error("offline"); };
  chatScope.set("currentNode", "conv-1", "m3");
  await flushMicrotasks();
  assert.equal(markReadCalls.length, 5, "offline rejection attempts once for the new node without looping");

  // Unfocused window records focus=false and suppresses markRead.
  chatScope.set("focused", undefined, false);
  chatScope.set("currentNode", "conv-1", "m4");
  await flushMicrotasks();
  assert.equal(markReadCalls.length, 5, "unfocused window does not call markRead");
  assert.deepEqual(focusCalls.at(-1), ["conv-1", false]);
  unmountChat();

  // 2) Work tpp conversation clears local unread (oZ) via L4(scope, convId) and skips when read.
  markReadCalls.length = 0;
  markReadImpl = async (scope, id) => {
    scope.set("localUnread", id, false);
  };
  const tppScope = createReactiveScope({
    focused: true,
    "serverId:tpp-1": "srv-tpp-1",
    "origin:tpp-1": "tpp",
    "localUnread:tpp-1": false,
    "asyncStatus:tpp-1": null,
    "turnState:tpp-1": "idle",
    "currentNode:tpp-1": "t1",
    "manualUnread:tpp-1": null,
    "convQuery:srv-tpp-1": { data: { id: "srv-tpp-1" } },
  });
  const unmountTpp = mountMarkRead(tppScope, "tpp-1", true);
  await flushMicrotasks();
  assert.deepEqual(markReadCalls, [], "already-read tpp conversation does not call markRead");
  tppScope.set("localUnread", "tpp-1", true);
  await flushMicrotasks();
  assert.deepEqual(markReadCalls, ["tpp-1"], "unread tpp conversation clears local unread via convId");
  unmountTpp();
  assert.deepEqual(logs, []);
});

const usageBannerFixture = `function createUsageBannerModule(){
const memo=() => Array(40).fill(Symbol.for("react.memo_cache_sentinel"));
const warningId="codex.upsellBanner.enterprise.warning.title";
const hooks=[];
function useAuth(){hooks.push("auth");return{accountId:"acc-1",userId:"usr-1"}}
function useAtom(name){hooks.push(name);return{data:null}}
function useRef(init){hooks.push("ref");return{current:init}}
function B(e){
  let t,n,o,l=memo(),i={active:!0,hardBlocked:!0},s={account_id:"acc-1",rate_limit_upsell:{banner_type:"plus_rate_limit_reached",ctas:[{action:"reset_usage"}]}},c=!0,d=s?.rate_limit_upsell;
  t=d?.banner_type==="workspace_member_usage_limit_reached";
  let u=t;
  n=null!=s&&(!e||u||c)&&(i.active||i.hardBlocked||c||null!=s.rate_limit_upsell);
  let m=i.hardBlocked||c;
  return l[9]!==s||l[10]!==n||l[11]!==m?(o={canShowUsageBanners:n,imageGenerationLimit:null,onDismissImageGenerationLimit:null,rateLimit:s,sendBlocked:m},l[9]=s,l[10]=n,l[11]=m,l[12]=o):o=l[12],o;
}
function L(e,t){
  let n,s,c,d,u,m,p=memo(),{canShowUsageBanners:f,imageGenerationLimit:h,rateLimit:g,selectedModel:y,sendBlocked:v}=e,_=e.hostId??"local",{accountId:S,userId:w}=useAuth(),A=useAtom("imgFailure"),E=useRef(null);
  n=null!=h&&null!=A?"img-key":void 0;
  let I=n;
  s={accountId:S,userId:w,selectedModel:y};
  let T=f&&null!=h;
  c={enabled:T};
  let{data:M}=useAtom(c.enabled?"imgQuery:on":"imgQuery:off"),D=null==h||v?g:M??g,R=D?.rate_limit_upsell,N=R?.banner_type==="image_generation_limit_reached",B2=useAtom("luna");
  d=f&&null!=g&&null!=e.rateLimitWarningThreshold?{type:"enterprise-warning",warningId}:e.lowerPriorityContent??null;
  let U=d;
  u=null!=D&&null!=R?{banner:R,fallbackContent:"unified"===t?null:U,hostId:_,mode:t,status:D,props:e}:null;
  let P=u;
  return m={backend:P,hostId:_,status:D,render:n=>!f||null==P||"legacy"!==t&&null==n?U:{type:"upsell-banner",banner:N?P.banner:n}},m;
}
return{yw:B,qs:L,hooks};
}`;

test("composer usage banners leave safety content, hooks and send blocking intact", async () => {
  const { patch, logs } = await installPatch();
  const assetUrl = "app://-/assets/async/220329.ab050e1e0c.js";
  const patched = patch(usageBannerFixture, assetUrl);
  assert.ok(patched.includes("/*codey-composer-usage-banner-state*/"));
  assert.ok(patched.includes("/*codey-composer-usage-banner-skip*/"));
  assert.equal(patch(patched, assetUrl), null);
  assert.deepEqual(logs, []);

  const mod = Function(`${patched};return createUsageBannerModule()`)();
  const state = mod.yw(false);
  assert.equal(state.canShowUsageBanners, false);
  assert.equal(state.rateLimit, null);
  assert.equal(state.sendBlocked, true);

  const safetyFallback = { type: "safety-banner" };
  const legacy = mod.qs({
    canShowUsageBanners: true,
    imageGenerationLimit: { resetsAt: 9999999999 },
    rateLimit: {
      account_id: "acc-1",
      rate_limit_upsell: { title: "You’re out of Codex and Work usage" },
    },
    rateLimitWarningThreshold: 85,
    selectedModel: "[plus] gpt-6.2-astra",
    sendBlocked: true,
    lowerPriorityContent: safetyFallback,
  }, "legacy");
  assert.equal(legacy.backend, null);
  assert.equal(legacy.status, null);
  assert.equal(legacy.render({ type: "rendered-upsell" }), safetyFallback);
  assert.deepEqual([...mod.hooks], ["auth", "imgFailure", "ref", "imgQuery:off", "luna"]);

  const unified = mod.qs({
    canShowUsageBanners: true,
    imageGenerationLimit: null,
    rateLimit: {
      account_id: "acc-1",
      rate_limit_upsell: { title: "You’re out of Codex and Work usage" },
    },
    rateLimitWarningThreshold: 90,
    selectedModel: "[plus] gpt-6.2-astra",
    sendBlocked: true,
  }, "unified");
  assert.equal(unified.backend, null);
  assert.equal(unified.status, null);
  assert.equal(unified.render({ type: "rendered-upsell" }), null);

  // Reordered destructuring keys and optional rspack temp var declarations still match.
  const reordered = usageBannerFixture.replace(
    "let n,s,c,d,u,m,p=memo(),{canShowUsageBanners:f,imageGenerationLimit:h,rateLimit:g,selectedModel:y,sendBlocked:v}=e,",
    "var tmp;let n,s,c,d,u,m,p=memo(),{selectedModel:y,rateLimit:g,sendBlocked:v,imageGenerationLimit:h,canShowUsageBanners:f}=e,",
  );
  const reorderedPatched = patch(reordered, "app://-/assets/async/220330.ab050e1e0c.js");
  assert.ok(reorderedPatched.includes("/*codey-composer-usage-banner-skip*/f=!1,h=null,g=null;"));
  assert.deepEqual(logs, []);
});

test("rspack settleRequest rewrites only the completed result before resolution and lifecycle reporting", async () => {
  const { logs, patch } = await installPatch();
  const source = [
    'class C{async sendRequest(e,t,n){if(null==this.dispatchMessage)throw Error("AppServerRequestClient is missing a message dispatcher");return this.enqueueRequest(e,t,n)}',
    'enqueueRequest(e,t,n,r=t=>{this.dispatchMessage?.("mcp-request",{request:t,hostId:this.hostId,widget:n?.widget})},i=null,a){if(a?.aborted)return Promise.reject(new Error("aborted"));log("mcp_request_enqueued");let{request:o,promise:l}=this.createRequest(e,t,n,i);r(o);return l}',
    'settleRequest(e,t,n,r,i){"completed"===r.type?t.resolve(r.result):t.reject(i),this.emitRequestLifecycleEvent({...r,id:e,endedAtMs:n,hostId:this.hostId,method:t.method})}}',
  ].join("");
  const patched = patch(source);
  assert.ok(patched);
  assert.equal(patch(patched), null);
  const calls = [];
  const nativeResult = { data: [{ id: "native" }] };
  const rewritten = { data: [{ id: "configured" }] };
  globalThis.__codeyModelWhitelistPatch = {
    rewriteIncomingResult(method, result) {
      assert.equal(method, "model/list");
      assert.equal(result, nativeResult);
      calls.push(["rewrite"]);
      return rewritten;
    },
  };
  const C = Function("log", `${patched};return C`)(() => {});
  const client = new C();
  client.emitRequestLifecycleEvent = (event) => calls.push([event.type, event.result]);
  const pending = {
    method: "model/list",
    resolve: (value) => calls.push(["resolved", value]),
    reject: (error) => calls.push(["rejected", error]),
  };
  client.settleRequest("req-1", pending, 123, { type: "completed", result: nativeResult });
  const error = new Error("failed");
  client.settleRequest("req-2", pending, 124, { type: "failed" }, error);
  assert.deepEqual(calls, [
    ["rewrite"], ["resolved", rewritten], ["completed", rewritten],
    ["rejected", error], ["failed", undefined],
  ]);
  assert.deepEqual(logs, []);
});

test("rspack 26.1123 skips comma-declared turn analytics and preserves the paste limit export", async () => {
  const { logs, patch } = await installPatch();
  const source = [
    'const exports={other:()=>5e3,huD:()=>5e3};',
    'async function run(git,vis){let ctx={capture:async function(e){try{return await (0,git.V)("git").request({method:"turn-diff-capture-start",params:{operationSource:"turn_diff_analytics"}})}catch(e){return console.warn("Failed to start turn diff analytics capture",{}),null}}(0),visualizationSnapshot:(async function(e){return await vis()})(0).catch(e=>(console.warn("Failed to start visualization turn diff snapshot",{safe:{},sensitive:{error:e}}),null))};',
    'let [u,c]=await Promise.all([ctx.capture,ctx.visualizationSnapshot]),[p,h]=await Promise.all([(0,git.V)("git").request({method:"turn-diff-capture-complete",params:{operationSource:"turn_diff_analytics"}}),null==c||!vis()?null:(async function(e){return await vis()})(0).catch(e=>(console.warn("Failed to complete visualization turn diff snapshot",{safe:{},sensitive:{error:e}}),null))]);if(p.diff)return 1;return 2}',
  ].join("");
  const patched = patch(source);
  assert.ok(patched?.includes("/*codey-turn-diff-analytics-skip*/"));
  assert.ok(patched?.includes("/*codey-turn-diff-complete-skip*/"));
  assert.equal(patch(patched), null);
  const { run, exports } = Function(`${patched};return{run,exports}`)();
  const unexpected = () => assert.fail("turned-off analytics executed");
  await run({ V: unexpected }, unexpected);
  assert.deepEqual([exports.other(), exports.huD()], [5_000, 500_000]);
  assert.deepEqual(logs, []);
});

test("rspack slim pet query preserves the newer avatar directory result shape", async () => {
  const { logs, patch } = await installPatch({ disablePet: true });
  const source = [
    'function list(i){let k=["custom-avatars"];return {queryKey:k,queryFn:()=>i.appServices.customAvatars.load(),enabled:!0,networkMode:"always"}}',
    'function byId(i,id){return i.appServices.customAvatars.loadAvatar(id)}',
  ].join("");
  const patched = patch(source);
  assert.ok(patched?.includes("/*codey-custom-avatars-slim-skip*/"));
  assert.equal(patch(patched), null);
  const list = Function(`${patched};return list`)();
  const avatars = await list({}).queryFn();
  assert.deepEqual(avatars, { avatarDirectory: null, avatars: [] });
  assert.deepEqual(logs, []);
});
