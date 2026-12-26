use std::path::Path;
use std::time::SystemTime;

use super::anchors::*;
use super::cache::*;
use super::*;

type TestSocket = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

struct TestService {
    socket: TestSocket,
    context: Arc<ServiceContext>,
    client: tokio::task::JoinHandle<Result<()>>,
}

impl TestService {
    async fn start(cache_dir: &Path) -> Self {
        Self::start_with(cache_dir, |_| {}).await
    }

    async fn start_with(cache_dir: &Path, configure: impl FnOnce(&mut ServiceContext)) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let mut context = ServiceContext::new(true, cache_dir.to_path_buf());
        configure(&mut context);
        let context = Arc::new(context);
        let client = tokio::spawn({
            let context = context.clone();
            async move {
                let url = format!("ws://{address}");
                let socket = codey_runtime_core::bridge::connect_cdp_websocket(&url)
                    .await
                    .unwrap();
                serve(socket, context).await
            }
        });
        let (stream, _) = listener.accept().await.unwrap();
        let socket = tokio_tungstenite::accept_async(stream).await.unwrap();
        Self {
            socket,
            context,
            client,
        }
    }

    async fn recv(&mut self) -> Value {
        loop {
            let message = tokio::time::timeout(Duration::from_secs(2), self.socket.next())
                .await
                .expect("service should send a command")
                .unwrap()
                .unwrap();
            if let Message::Text(text) = message {
                return serde_json::from_str(&text).unwrap();
            }
        }
    }

    async fn expect(&mut self, method: &str) -> Value {
        let command = self.recv().await;
        assert_eq!(command["method"], method, "{command}");
        command
    }

    async fn send(&mut self, payload: Value) {
        self.socket
            .send(Message::Text(payload.to_string().into()))
            .await
            .unwrap();
    }

    async fn reply(&mut self, command: &Value, result: Value) {
        self.send(json!({ "id": command["id"], "result": result }))
            .await;
    }

    async fn install_patch_entry(&mut self, object_id: &str) -> Value {
        let evaluate = self.expect("Runtime.evaluate").await;
        assert_eq!(evaluate["params"]["returnByValue"], false);
        assert!(
            evaluate["params"]["expression"]
                .as_str()
                .unwrap()
                .contains("__codeyRendererPatchEntry")
        );
        self.reply(&evaluate, json!({ "result": { "objectId": object_id } }))
            .await;
        evaluate
    }

    async fn answer_startup(&mut self, targets: Value) {
        let auto_attach = self.expect("Target.setAutoAttach").await;
        assert_eq!(auto_attach["params"]["waitForDebuggerOnStart"], true);
        self.reply(&auto_attach, json!({})).await;
        let listed = self.expect("Target.getTargets").await;
        self.reply(&listed, json!({ "targetInfos": targets })).await;
    }

    async fn attach_page(&mut self, session: &str, target: &str, url: &str, waiting: bool) {
        self.send(json!({ "method": "Target.attachedToTarget", "params": {
            "sessionId": session, "waitingForDebugger": waiting,
            "targetInfo": { "targetId": target, "type": "page", "url": url }
        }}))
        .await;
        let fetch = self.expect("Fetch.enable").await;
        assert_eq!(fetch["sessionId"], session);
        self.reply(&fetch, json!({})).await;
    }

    async fn finish(mut self) {
        self.socket.close(None).await.unwrap();
        while let Some(Ok(_)) = self.socket.next().await {}
        self.client.await.unwrap().unwrap();
    }
}

fn paused(session: &str, request_id: &str, url: &str, response: bool) -> Value {
    let mut params = json!({ "requestId": request_id, "request": { "url": url } });
    if response {
        params["responseStatusCode"] = json!(200);
        params["responseHeaders"] = json!([
            { "name": "Content-Type", "value": "text/javascript" },
            { "name": "Content-Length", "value": "3" },
        ]);
    }
    json!({ "method": "Fetch.requestPaused", "sessionId": session, "params": params })
}

#[tokio::test]
async fn startup_animation_resumes_the_page_before_registering_the_player() {
    let temp = tempfile::tempdir().unwrap();
    let mut service = TestService::start_with(temp.path(), |context| {
        context.startup_animation = true;
    })
    .await;
    service.answer_startup(json!([])).await;
    service
        .attach_page(
            "aux-session",
            "aux",
            "app://-/index.html?initialRoute=%2Fglobal-dictation",
            true,
        )
        .await;
    // 指定初始路由的辅助窗口直接恢复。
    let aux_resume = service.expect("Runtime.runIfWaitingForDebugger").await;
    assert_eq!(aux_resume["sessionId"], "aux-session");
    service.attach_page("main-session", "main", "", true).await;
    // 暂停的渲染器无法应答 Page.enable。
    let resume = service.expect("Runtime.runIfWaitingForDebugger").await;
    assert_eq!(resume["sessionId"], "main-session");
    let page_enable = service.expect("Page.enable").await;
    assert_eq!(page_enable["sessionId"], "main-session");
    service.reply(&page_enable, json!({})).await;
    let script = service
        .expect("Page.addScriptToEvaluateOnNewDocument")
        .await;
    assert_eq!(script["sessionId"], "main-session");
    assert_eq!(script["params"]["worldName"], "codey-startup");
    assert_eq!(script["params"]["runImmediately"], true);
    service
        .reply(&script, json!({ "identifier": "startup" }))
        .await;

    service
        .attach_page(
            "restore-session",
            "restore-main",
            "app://-/index.html?restoreLastRoute=1",
            true,
        )
        .await;
    let restore_resume = service.expect("Runtime.runIfWaitingForDebugger").await;
    assert_eq!(restore_resume["sessionId"], "restore-session");
    let restore_page_enable = service.expect("Page.enable").await;
    assert_eq!(restore_page_enable["sessionId"], "restore-session");
    service.reply(&restore_page_enable, json!({})).await;
    let restore_script = service
        .expect("Page.addScriptToEvaluateOnNewDocument")
        .await;
    assert_eq!(restore_script["sessionId"], "restore-session");
    assert_eq!(restore_script["params"]["worldName"], "codey-startup");
    service
        .reply(&restore_script, json!({ "identifier": "startup-restore" }))
        .await;

    service.finish().await;
}

#[tokio::test]
async fn stalled_startup_page_enable_never_blocks_fetch_source_gate_patching() {
    let temp = tempfile::tempdir().unwrap();
    let mut service = TestService::start_with(temp.path(), |context| {
        context.startup_animation = true;
    })
    .await;
    service.answer_startup(json!([])).await;
    service.attach_page("main-session", "main", "", true).await;
    let resume = service.expect("Runtime.runIfWaitingForDebugger").await;
    assert_eq!(resume["sessionId"], "main-session");
    let page_enable = service.expect("Page.enable").await;
    assert_eq!(page_enable["sessionId"], "main-session");
    // 模拟冷启动时 Page.enable 无响应。
    let url = "app://-/assets/async/49792.d8d33ace73.js";
    service
        .send(paused("main-session", "r-gate", url, true))
        .await;
    let body = service.expect("Fetch.getResponseBody").await;
    service
        .reply(
            &body,
            json!({ "body": "codex-message-from-view old.sendMessageFromView Failed to send message from view" }),
        )
        .await;
    let evaluate = service.expect("Runtime.evaluate").await;
    service
        .reply(
            &evaluate,
            json!({ "result": { "type": "object", "objectId": "obj-gate" } }),
        )
        .await;
    let call_fn = service.expect("Runtime.callFunctionOn").await;
    service
        .reply(
            &call_fn,
            json!({ "result": { "value": { "installed": true, "cachedFailures": 0, "patched": "patchedGate()", "logs": [] } } }),
        )
        .await;
    let fulfill = service.expect("Fetch.fulfillRequest").await;
    service.reply(&fulfill, json!({})).await;

    service.finish().await;
}

#[tokio::test]
async fn new_pages_resume_only_after_interception_is_in_place() {
    let temp = tempfile::tempdir().unwrap();
    let mut service = TestService::start(temp.path()).await;
    service.answer_startup(json!([])).await;
    service
        .send(json!({ "method": "Target.attachedToTarget", "params": {
            "sessionId": "worker-session", "waitingForDebugger": true,
            "targetInfo": { "targetId": "worker", "type": "service_worker", "url": "" }
        }}))
        .await;
    let resume_worker = service.expect("Runtime.runIfWaitingForDebugger").await;
    assert_eq!(resume_worker["sessionId"], "worker-session");
    let detach = service.expect("Target.detachFromTarget").await;
    assert_eq!(detach["params"]["sessionId"], "worker-session");

    service
        .send(json!({ "method": "Target.attachedToTarget", "params": {
            "sessionId": "page-session", "waitingForDebugger": true,
            "targetInfo": { "targetId": "main", "type": "page", "url": "" }
        }}))
        .await;
    let fetch = service.expect("Fetch.enable").await;
    assert_eq!(fetch["sessionId"], "page-session");
    let patterns = fetch["params"]["patterns"].as_array().unwrap();
    assert!(patterns.iter().all(|pattern| {
        let expected_type = if pattern["urlPattern"] == PET_SPRITE_URL_PATTERN {
            "Image"
        } else if pattern["urlPattern"] == CSS_ASSET_URL_PATTERN {
            "Stylesheet"
        } else {
            "Script"
        };
        pattern["resourceType"] == expected_type
            && pattern["requestStage"] == "Request"
            && pattern["urlPattern"]
                .as_str()
                .unwrap()
                .starts_with("app://*/assets/")
    }));
    // 拦截落位前不能放行。
    assert!(
        tokio::time::timeout(Duration::from_millis(100), service.socket.next())
            .await
            .is_err()
    );
    service.reply(&fetch, json!({})).await;
    let resume = service.expect("Runtime.runIfWaitingForDebugger").await;
    assert_eq!(resume["sessionId"], "page-session");
    assert!(
        service
            .context
            .page_stats("main")
            .unwrap()
            .attached_before_load
    );
    service.finish().await;
}

#[tokio::test]
async fn failed_mount_releases_and_detaches_the_paused_target() {
    let temp = tempfile::tempdir().unwrap();
    let mut service = TestService::start(temp.path()).await;
    service.answer_startup(json!([])).await;
    service
        .send(json!({ "method": "Target.attachedToTarget", "params": {
            "sessionId": "s1", "waitingForDebugger": true,
            "targetInfo": { "targetId": "main", "type": "page", "url": "" }
        }}))
        .await;
    let fetch = service.expect("Fetch.enable").await;
    service
        .send(json!({ "id": fetch["id"], "error": { "message": "unavailable" } }))
        .await;
    let resume = service.expect("Runtime.runIfWaitingForDebugger").await;
    assert_eq!(resume["sessionId"], "s1");
    let detach = service.expect("Target.detachFromTarget").await;
    assert_eq!(detach["params"]["sessionId"], "s1");
    assert!(service.context.page_stats("main").is_none());
    service.finish().await;
}

#[tokio::test]
async fn chinese_locale_is_rewritten_through_the_browser_service() {
    let temp = tempfile::tempdir().unwrap();
    let mut service = TestService::start(temp.path()).await;
    service.answer_startup(json!([])).await;
    service.attach_page("s1", "main", "", true).await;
    service.expect("Runtime.runIfWaitingForDebugger").await;
    let url = "app://-/assets/initialize-app-host-services-b944587b60fb.js";
    let source = "function resolveLocale(a,bp,Au){const dynamicConfigId=`72216192`,enableI18n=`enable_i18n`;let o=a?.get(enableI18n,!1);let s=o,c=a?.get(`locale_source`,`IDE`),l=bp(Au.localeOverride);return {enabled:s,source:c,locale:l}}";
    service.send(paused("s1", "locale", url, true)).await;
    let body = service.expect("Fetch.getResponseBody").await;
    service.reply(&body, json!({ "body": source })).await;
    let evaluate = service.expect("Runtime.evaluate").await;
    service
        .reply(
            &evaluate,
            json!({ "result": { "objectId": "locale-entry" } }),
        )
        .await;
    let call = service.expect("Runtime.callFunctionOn").await;
    assert_eq!(call["params"]["objectId"], "locale-entry");
    let expression_path = temp.path().join("expression.json");
    std::fs::write(
        &expression_path,
        json!({ "install": evaluate["params"]["expression"], "call": call["params"] }).to_string(),
    )
    .unwrap();
    let output = std::process::Command::new("node")
            .args(["-e", r#"
const vm = require('node:vm');
const { install, call } = JSON.parse(require('node:fs').readFileSync(process.argv[1], 'utf8'));
const context = vm.createContext({ URL, console, Symbol });
const entry = vm.runInContext(install, context);
const run = vm.runInContext(`(${call.functionDeclaration})`, context);
const result = run.call(entry, ...call.arguments.map(({value}) => value));
const locale = vm.runInNewContext(result.patched + ';resolveLocale({get:()=>false},()=>"en-US",{})');
require('node:assert/strict').equal(locale.locale, 'zh-CN');
require('node:assert/strict').equal(locale.enabled, true);
process.stdout.write(JSON.stringify(result));
"#])
            .arg(&expression_path)
            .output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let outcome: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(outcome["logs"], json!([]));
    service
        .reply(&call, json!({ "result": { "value": outcome } }))
        .await;
    let fulfill = service.expect("Fetch.fulfillRequest").await;
    let patched = base64::engine::general_purpose::STANDARD
        .decode(fulfill["params"]["body"].as_str().unwrap())
        .unwrap();
    assert_eq!(
        String::from_utf8(patched).unwrap(),
        outcome["patched"].as_str().unwrap()
    );
    service.reply(&fulfill, json!({})).await;
    service.finish().await;
}

#[tokio::test]
async fn renderer_asset_mismatches_are_rechecked_on_the_next_launch() {
    for patched in [None, Some("other_patch()".to_string())] {
        let temp = tempfile::tempdir().unwrap();
        for _launch in 0..2 {
            let mut service = TestService::start(temp.path()).await;
            service.answer_startup(json!([])).await;
            service.attach_page("s1", "main", "", true).await;
            service.expect("Runtime.runIfWaitingForDebugger").await;
            let url = "app://-/assets/123.0123456789.js";
            service.send(paused("s1", "request", url, false)).await;
            let intercept = service.expect("Fetch.continueRequest").await;
            assert_eq!(intercept["params"]["interceptResponse"], true);
            service.reply(&intercept, json!({})).await;
            service.send(paused("s1", "request", url, true)).await;
            let body = service.expect("Fetch.getResponseBody").await;
            service
                .reply(
                    &body,
                    json!({"body": "supportsIndependentSpeedModes;ultrafast_mode"}),
                )
                .await;
            service.install_patch_entry("mismatch-entry").await;
            let evaluate = service.expect("Runtime.callFunctionOn").await;
            let log = json!({"operation": "renderer_patch:service tier access", "error": "gate matched 0 times"}).to_string();
            service
                .reply(
                    &evaluate,
                    json!({"result": {"value": {
                        "installed": true, "cachedFailures": 0, "patched": patched, "logs": [log]
                    }}}),
                )
                .await;
            let response = service
                .expect(if patched.is_some() {
                    "Fetch.fulfillRequest"
                } else {
                    "Fetch.continueRequest"
                })
                .await;
            service.reply(&response, json!({})).await;
            let context = service.context.clone();
            service.finish().await;
            assert!(context.cache.load(url).await.is_none());
            assert_eq!(context.page_stats("main").unwrap().failed_gates, 1);
            // 重复求值不再输出日志时，仍不能把该资产写入缓存。
            context.cache_response(url, None);
            assert!(!context.cache.is_known_unchanged(url));
            assert!(context.cache.load(url).await.is_none());
        }
    }
}

#[tokio::test]
async fn existing_pages_are_attached_explicitly() {
    let temp = tempfile::tempdir().unwrap();
    let mut service = TestService::start(temp.path()).await;
    service
        .answer_startup(json!([
            { "targetId": "main", "type": "page", "url": "about:blank" },
            { "targetId": "sandbox", "type": "webview", "url": "codex-sandbox://x" },
        ]))
        .await;
    let attach = service.expect("Target.attachToTarget").await;
    assert_eq!(
        attach["params"],
        json!({ "targetId": "main", "flatten": true })
    );
    service.reply(&attach, json!({ "sessionId": "s1" })).await;
    // 已加载完的页面也挂上（后续按需加载的脚本仍可改写），但记为未覆盖首个文档。
    service
        .attach_page("s2", "loaded", "app://-/index.html", false)
        .await;
    let stats = service.context.page_stats("loaded").unwrap();
    assert!(!stats.attached_before_load);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), service.socket.next())
            .await
            .is_err()
    );
    service.finish().await;
}

#[tokio::test]
async fn misses_patch_in_the_page_and_hits_fulfill_from_cache() {
    let temp = tempfile::tempdir().unwrap();
    let mut service = TestService::start(temp.path()).await;
    service.answer_startup(json!([])).await;
    service
        .attach_page("s1", "main", "about:blank", false)
        .await;

    let url = "app://-/assets/app-primary-b4ce9e46e8cf.js";
    service.send(paused("s1", "r1", url, false)).await;
    let intercept = service.expect("Fetch.continueRequest").await;
    assert_eq!(intercept["params"]["interceptResponse"], true);
    service.reply(&intercept, json!({})).await;

    service.send(paused("s1", "r1", url, true)).await;
    let body = service.expect("Fetch.getResponseBody").await;
    let encoded = base64::engine::general_purpose::STANDARD.encode("old.sendMessageFromView");
    service
        .reply(&body, json!({ "body": encoded, "base64Encoded": true }))
        .await;
    let install = service.install_patch_entry("obj-1").await;
    assert_eq!(install["sessionId"], "s1");
    let evaluate = service.expect("Runtime.callFunctionOn").await;
    assert_eq!(evaluate["params"]["objectId"], "obj-1");
    assert_eq!(
        evaluate["params"]["arguments"],
        json!([{ "value": url }, { "value": "old.sendMessageFromView" }])
    );
    service
        .reply(
            &evaluate,
            json!({ "result": { "value": { "installed": true, "cachedFailures": 0, "patched": "new()", "logs": [] } } }),
        )
        .await;
    let fulfill = service.expect("Fetch.fulfillRequest").await;
    assert_eq!(
        fulfill["params"]["body"],
        base64::engine::general_purpose::STANDARD.encode("new()")
    );
    assert_eq!(
        fulfill["params"]["responseHeaders"],
        json!([{ "name": "Content-Type", "value": "text/javascript" }])
    );
    service.reply(&fulfill, json!({})).await;

    // 另一个窗口加载同一资产：请求阶段直接用缓存，不再读正文或求值。缓存
    // 写入是异步的，尚未落盘时会先要求响应阶段暂停。
    service
        .attach_page("s2", "second", "about:blank", false)
        .await;
    let mut cached = None;
    for attempt in 0..50 {
        let request_id = format!("again-{attempt}");
        service.send(paused("s2", &request_id, url, false)).await;
        let command = service.recv().await;
        if command["method"] == "Fetch.fulfillRequest" {
            cached = Some(command);
            break;
        }
        assert_eq!(command["method"], "Fetch.continueRequest");
        service.reply(&command, json!({})).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let cached = cached.expect("the patched asset should be served from the cache");
    assert_eq!(cached["params"]["body"], fulfill["params"]["body"]);
    assert_eq!(cached["params"]["responseCode"], 200);
    assert_eq!(
        cached["params"]["responseHeaders"],
        fulfill["params"]["responseHeaders"]
    );
    service.reply(&cached, json!({})).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let stats = service.context.page_stats("main").unwrap();
    assert_eq!((stats.patched, stats.cache_hits), (1, 0));
    let second = service.context.page_stats("second").unwrap();
    assert_eq!((second.patched, second.cache_hits), (1, 1));
    service.finish().await;
}

#[tokio::test]
async fn paused_assets_are_fulfilled_or_continued_with_rewrite_statistics() {
    let source = include_str!("../../../tests/fixtures/codex-service-tier-shared.js");
    for patched in [true, false] {
        let temp = tempfile::tempdir().unwrap();
        let mut service = TestService::start(temp.path()).await;
        service.answer_startup(json!([])).await;
        service
            .attach_page("s1", "main", "about:blank", false)
            .await;
        let url = "app://-/assets/app-shared-52443cbe9ac4.js";
        let mut event = paused("s1", "asset", url, true);
        event["params"]["responseStatusCode"] = json!(203);
        service.send(event).await;
        let body = service.expect("Fetch.getResponseBody").await;
        service
                .reply(
                    &body,
                    json!({ "body": base64::engine::general_purpose::STANDARD.encode(source), "base64Encoded": true }),
                )
                .await;
        service.install_patch_entry("asset-entry").await;
        let evaluate = service.expect("Runtime.callFunctionOn").await;
        assert_eq!(evaluate["params"]["arguments"][1]["value"], source);
        service
            .reply(
                &evaluate,
                json!({ "result": { "value": {
                "installed": true, "cachedFailures": 0, "patched": patched.then_some("rewritten"), "logs": []
            } } }),
            )
            .await;
        if patched {
            let fulfill = service.expect("Fetch.fulfillRequest").await;
            assert_eq!(fulfill["params"]["responseCode"], 203);
            assert_eq!(fulfill["params"]["body"], "cmV3cml0dGVu");
            assert_eq!(
                fulfill["params"]["responseHeaders"],
                json!([
                    { "name": "Content-Type", "value": "text/javascript" }
                ])
            );
            service.reply(&fulfill, json!({})).await;
        } else {
            let pass = service.expect("Fetch.continueRequest").await;
            assert_eq!(pass["params"], json!({ "requestId": "asset" }));
        }
        tokio::time::timeout(Duration::from_secs(2), async {
            while service.context.cache.load(url).await.is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let stats = service.context.page_stats("main").unwrap();
        assert_eq!(stats.patched, u64::from(patched));
        // 无需改写是正常结果，只有失败才累计 skipped。
        assert_eq!(stats.skipped, 0);
        service.finish().await;
    }
}

#[tokio::test]
async fn failed_evaluation_passes_the_original_response_through_uncached() {
    let temp = tempfile::tempdir().unwrap();
    let mut service = TestService::start(temp.path()).await;
    service.answer_startup(json!([])).await;
    service.attach_page("s1", "main", "", true).await;
    let _ = service.expect("Runtime.runIfWaitingForDebugger").await;
    let url = "app://-/assets/app-initial-90eb42395b7d.js";
    service.send(paused("s1", "r1", url, true)).await;
    let body = service.expect("Fetch.getResponseBody").await;
    service
        .reply(&body, json!({ "body": "old.sendMessageFromView" }))
        .await;
    service.install_patch_entry("asset-entry").await;
    let evaluate = service.expect("Runtime.callFunctionOn").await;
    service
        .reply(
            &evaluate,
            json!({ "result": { "value": { "installed": false, "cachedFailures": 0, "logs": [] } } }),
        )
        .await;
    let pass = service.expect("Fetch.continueRequest").await;
    assert_eq!(pass["params"], json!({ "requestId": "r1" }));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(service.context.page_stats("main").unwrap().skipped, 1);
    assert!(service.context.cache.load(url).await.is_none());
    service.finish().await;
}

#[tokio::test]
async fn second_miss_reuses_installed_patch_entry_and_recovers_from_stale_object_id() {
    let temp = tempfile::tempdir().unwrap();
    let mut service = TestService::start(temp.path()).await;
    service.answer_startup(json!([])).await;
    service.attach_page("s1", "main", "", true).await;
    let _ = service.expect("Runtime.runIfWaitingForDebugger").await;

    let body_text =
        "codex-message-from-view old.sendMessageFromView Failed to send message from view";
    let url1 = "app://-/assets/async/111111.aaaaaaaa.js";
    service.send(paused("s1", "r1", url1, true)).await;
    let b1 = service.expect("Fetch.getResponseBody").await;
    service.reply(&b1, json!({ "body": body_text })).await;
    let eval1 = service.expect("Runtime.evaluate").await;
    service
        .reply(
            &eval1,
            json!({ "result": { "type": "object", "objectId": "obj-1" } }),
        )
        .await;
    let call1 = service.expect("Runtime.callFunctionOn").await;
    assert_eq!(call1["params"]["objectId"], "obj-1");
    service
        .reply(
            &call1,
            json!({ "result": { "value": { "installed": true, "cachedFailures": 0, "patched": "p1()", "logs": [] } } }),
        )
        .await;
    let fulfill1 = service.expect("Fetch.fulfillRequest").await;
    service.reply(&fulfill1, json!({})).await;

    // 第二个未命中 chunk 直接复用 objectId，不再发送 Runtime.evaluate。
    let url2 = "app://-/assets/async/222222.bbbbbbbb.js";
    service.send(paused("s1", "r2", url2, true)).await;
    let b2 = service.expect("Fetch.getResponseBody").await;
    service.reply(&b2, json!({ "body": body_text })).await;
    let call2 = service.expect("Runtime.callFunctionOn").await;
    assert_eq!(call2["params"]["objectId"], "obj-1");
    service
        .reply(
            &call2,
            json!({ "result": { "value": { "installed": true, "cachedFailures": 1, "patched": "p2()", "logs": [] } } }),
        )
        .await;
    let fulfill2 = service.expect("Fetch.fulfillRequest").await;
    service.reply(&fulfill2, json!({})).await;

    // 重载导致旧 objectId 失效时，自动重新安装入口并重试 callFunctionOn。
    let url3 = "app://-/assets/async/333333.cccccccc.js";
    service.send(paused("s1", "r3", url3, true)).await;
    let b3 = service.expect("Fetch.getResponseBody").await;
    service.reply(&b3, json!({ "body": body_text })).await;
    let stale_call = service.expect("Runtime.callFunctionOn").await;
    assert_eq!(stale_call["params"]["objectId"], "obj-1");
    service
        .send(json!({
            "id": stale_call["id"],
            "error": { "message": "Could not find object with given id" }
        }))
        .await;
    let eval2 = service.expect("Runtime.evaluate").await;
    service
        .reply(
            &eval2,
            json!({ "result": { "type": "object", "objectId": "obj-2" } }),
        )
        .await;
    let retry_call = service.expect("Runtime.callFunctionOn").await;
    assert_eq!(retry_call["params"]["objectId"], "obj-2");
    assert_eq!(retry_call["params"]["arguments"][1]["value"], body_text);
    service
        .reply(
            &retry_call,
            json!({ "result": { "value": { "installed": true, "cachedFailures": 0, "patched": "p3()", "logs": [] } } }),
        )
        .await;
    let fulfill3 = service.expect("Fetch.fulfillRequest").await;
    service.reply(&fulfill3, json!({})).await;
    let context = service.context.clone();
    service.finish().await;
    assert_eq!(context.page_stats("main").unwrap().failed_gates, 1);
    assert!(context.cache.load(url2).await.is_none());
}

#[tokio::test]
async fn cached_fulfillments_release_a_shared_limited_slot() {
    let temp = tempfile::tempdir().unwrap();
    let mut service = TestService::start(temp.path()).await;
    service.answer_startup(json!([])).await;
    service.attach_page("s1", "main", "", true).await;
    let _ = service.expect("Runtime.runIfWaitingForDebugger").await;
    let url = "app://-/assets/app-shared-52443cbe9ac4.js";
    service
        .context
        .cache
        .store(
            url,
            Some(StoredPatch {
                status: 200,
                headers: vec![json!({ "name": "Content-Type", "value": "text/javascript" })],
                body_base64: base64::engine::general_purpose::STANDARD.encode("patched()"),
            }),
        )
        .await;

    for request_id in ["r1", "r2", "r3"] {
        service.send(paused("s1", request_id, url, false)).await;
    }
    let first = service.expect("Fetch.fulfillRequest").await;
    let second = service.expect("Fetch.fulfillRequest").await;
    assert_ne!(first["params"]["requestId"], second["params"]["requestId"]);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), service.recv())
            .await
            .is_err()
    );
    service.reply(&first, json!({})).await;
    let third = service.expect("Fetch.fulfillRequest").await;
    assert_ne!(third["params"]["requestId"], first["params"]["requestId"]);
    assert_ne!(third["params"]["requestId"], second["params"]["requestId"]);
    service.reply(&second, json!({})).await;
    service.reply(&third, json!({})).await;
    service.finish().await;
}

#[tokio::test]
async fn cold_responses_and_cached_requests_share_slots_without_holding_idle_permits() {
    let temp = tempfile::tempdir().unwrap();
    let mut service = TestService::start(temp.path()).await;
    service.answer_startup(json!([])).await;
    service.attach_page("s1", "main", "", true).await;
    let _ = service.expect("Runtime.runIfWaitingForDebugger").await;
    let cached_url = "app://-/assets/app-shared-52443cbe9ac4.js";
    let cold_url = "app://-/assets/app-initial-90eb42395b7d.js";
    service
        .context
        .cache
        .store(
            cached_url,
            Some(StoredPatch {
                status: 200,
                headers: Vec::new(),
                body_base64: base64::engine::general_purpose::STANDARD.encode("patched()"),
            }),
        )
        .await;

    service.send(paused("s1", "cold", cold_url, false)).await;
    let intercept = service.expect("Fetch.continueRequest").await;
    assert_eq!(intercept["params"]["interceptResponse"], true);
    service.reply(&intercept, json!({})).await;

    service
        .send(paused("s1", "warm-1", cached_url, false))
        .await;
    let first = service.expect("Fetch.fulfillRequest").await;
    service
        .send(paused("s1", "warm-2", cached_url, false))
        .await;
    let second = service.expect("Fetch.fulfillRequest").await;
    service.send(paused("s1", "cold", cold_url, true)).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(100), service.recv())
            .await
            .is_err()
    );
    service.reply(&first, json!({})).await;
    let body = service.expect("Fetch.getResponseBody").await;
    service
        .reply(&body, json!({ "body": "old.sendMessageFromView" }))
        .await;
    service.install_patch_entry("asset-entry").await;
    let evaluate = service.expect("Runtime.callFunctionOn").await;
    service
        .reply(
            &evaluate,
            json!({ "result": { "value": { "installed": true, "cachedFailures": 0, "patched": "new()", "logs": [] } } }),
        )
        .await;
    let fulfilled = service.expect("Fetch.fulfillRequest").await;
    service.reply(&fulfilled, json!({})).await;
    service.reply(&second, json!({})).await;
    service.finish().await;
}

#[tokio::test]
async fn cached_fulfillment_errors_release_the_shared_slot() {
    let temp = tempfile::tempdir().unwrap();
    let mut service = TestService::start(temp.path()).await;
    service.answer_startup(json!([])).await;
    service.attach_page("s1", "main", "", true).await;
    let _ = service.expect("Runtime.runIfWaitingForDebugger").await;
    let url = "app://-/assets/app-shared-52443cbe9ac4.js";
    service
        .context
        .cache
        .store(
            url,
            Some(StoredPatch {
                status: 200,
                headers: Vec::new(),
                body_base64: base64::engine::general_purpose::STANDARD.encode("patched()"),
            }),
        )
        .await;
    service.send(paused("s1", "r1", url, false)).await;
    let first = service.expect("Fetch.fulfillRequest").await;
    service.send(paused("s1", "r2", url, false)).await;
    let second = service.expect("Fetch.fulfillRequest").await;
    service.send(paused("s1", "r3", url, false)).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(100), service.recv())
            .await
            .is_err()
    );
    service
        .send(json!({
            "id": first["id"],
            "error": { "message": "request cancelled" }
        }))
        .await;
    let pass = service.expect("Fetch.continueRequest").await;
    assert_eq!(pass["params"], json!({ "requestId": "r1" }));
    let third = service.expect("Fetch.fulfillRequest").await;
    assert_eq!(third["params"]["requestId"], "r3");
    service.reply(&second, json!({})).await;
    service.reply(&third, json!({})).await;
    service.finish().await;
}

#[test]
fn renderer_asset_component_only_counts_current_launch_records() {
    let start = crate::chrono::DateTime::parse_from_rfc3339("2026-11-05T00:00:00.500Z")
        .unwrap()
        .with_timezone(&crate::chrono::Utc);
    let record = |time: &str| {
        json!({
            "timestamp": time, "platform": "test", "event": "patch_failed",
            "operation": "renderer_patch:service tier access", "error": "mismatch"
        })
        .to_string()
    };
    let old = record("2026-11-05T00:00:00.499Z");
    let current = record("2026-11-05T00:00:00.501Z");
    let scan = crate::renderer_asset_scan::AssetScan {
        numeric_chunks: 1,
        candidates: vec![],
        items: vec![],
    };
    let stats = Some(PageStats {
        attached_before_load: true,
        ..PageStats::default()
    });
    let old_failures = error_log::renderer_patch_failures_in(&old, start);
    assert_eq!(
        patch_component(stats, Some(&scan), &old_failures, false)["status"],
        "effective"
    );
    let failures = error_log::renderer_patch_failures_in(&format!("{old}\n{current}"), start);
    assert_eq!(failures, ["service tier access"]);
    let status = patch_component(stats, Some(&scan), &failures, false);
    assert_eq!(status["status"], "failed");
    assert!(
        status["error"]
            .as_str()
            .unwrap()
            .contains("service tier access")
    );
    assert_eq!(
        patch_component(None, Some(&scan), &failures, false)["status"],
        "executed"
    );
    assert_eq!(
        patch_component(stats, None, &failures, false)["status"],
        "executed"
    );
    assert_eq!(
        patch_component(Some(PageStats::default()), Some(&scan), &failures, false)["status"],
        "executed"
    );
}

#[test]
fn renderer_asset_component_surfaces_offline_failure() {
    let scan = crate::renderer_asset_scan::AssetScan {
        numeric_chunks: 1,
        candidates: vec![],
        items: vec![crate::renderer_asset_scan::ItemCoverage {
            label: "service tier access".into(),
            present: false,
            legacy: None,
            disable_pet: false,
        }],
    };
    let status = patch_component(
        Some(PageStats {
            attached_before_load: true,
            ..PageStats::default()
        }),
        Some(&scan),
        &[],
        false,
    );
    assert_eq!(status["status"], "failed");
    assert!(
        status["error"]
            .as_str()
            .unwrap()
            .contains("service tier access")
    );
}

#[test]
fn plain_response_source_moves_instead_of_copying() {
    let mut body = json!({ "result": { "body": "", "base64Encoded": false } });
    let stored = body
        .pointer_mut("/result/body")
        .and_then(|value| match value {
            Value::String(text) => Some(text),
            _ => None,
        })
        .unwrap();
    stored.push_str(&"x".repeat(8 << 20));
    let pointer = stored.as_ptr();
    let source = take_response_source(body).unwrap();
    assert_eq!(source.as_ptr(), pointer);
}

#[tokio::test]
async fn assets_without_patch_anchors_skip_page_evaluation() {
    let temp = tempfile::tempdir().unwrap();
    let mut service = TestService::start(temp.path()).await;
    service.answer_startup(json!([])).await;
    service.attach_page("s1", "main", "", true).await;
    let _ = service.expect("Runtime.runIfWaitingForDebugger").await;
    let url = "app://-/assets/async/634303.855e57c3e7.js";
    service.send(paused("s1", "r1", url, true)).await;
    let body = service.expect("Fetch.getResponseBody").await;
    service
        .reply(&body, json!({ "body": "export const icon=1;" }))
        .await;
    let pass = service.expect("Fetch.continueRequest").await;
    assert_eq!(pass["params"], json!({ "requestId": "r1" }));
    let mut cached = false;
    for _ in 0..50 {
        if matches!(
            service.context.cache.load(url).await,
            Some(CachedAsset::Unchanged)
        ) {
            cached = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        cached,
        "unrelated numeric chunks should be cached as unchanged"
    );
    service.finish().await;
}

#[test]
fn patch_anchor_table_parses_and_covers_every_gate_precondition() {
    let anchors = renderer_patch_anchors(RENDERER_ASSET_PATCH_SCRIPT).unwrap();
    for required in [
        "inactiveThreadUnsubscriber.clearConversationStreamOwnership",
        "sendMessageFromView",
        "AppServerRequestClient is missing a message dispatcher",
        "codex-avatar",
        "codex-pet-assets",
        "avatar-mascot-button",
        "use-avatar-options",
        "shouldPrewarmAvatarOverlay:",
        "forcePricingRefreshInBackground",
        "use_embedded_credit_checkout",
        "Desktop host did not provide its AppServerManager service",
        "includeUltraReasoningEffort:",
        "supportsIndependentSpeedModes",
        "serviceTierAccess:",
        "electron-app-state-snapshot-request",
        "activeInteractions=new Map",
        "locale_source",
        "useHiddenModels:",
        "modelPickerTriggerConfig:",
        "Failed to read service tier for request",
        "maybe_resume_owner_discovery_failed",
    ] {
        assert!(
            anchors.iter().any(|anchor| anchor == required),
            "{required}"
        );
    }
    let slim_anchors = renderer_patch_anchors_for_mode(RENDERER_ASSET_PATCH_SCRIPT, true).unwrap();
    let full_pet_anchors =
        renderer_patch_anchors_for_mode(RENDERER_ASSET_PATCH_SCRIPT, false).unwrap();
    assert_eq!(slim_anchors.len(), anchors.len());
    assert_eq!(
        full_pet_anchors.len() + PET_ONLY_PATCH_ANCHORS.len(),
        slim_anchors.len()
    );
    for pet_anchor in PET_ONLY_PATCH_ANCHORS {
        assert!(slim_anchors.iter().any(|anchor| anchor == pet_anchor));
        assert!(!full_pet_anchors.iter().any(|anchor| anchor == pet_anchor));
    }
    assert!(renderer_patch_anchors("const a=[];").is_err());
    assert!(
        renderer_patch_anchors(&format!("{PATCH_ANCHORS_START}[]{PATCH_ANCHORS_END}")).is_err()
    );
}

#[test]
fn prune_caps_entry_count_by_recent_use() {
    let temp = tempfile::tempdir().unwrap();
    let cache = PatchCache::new(temp.path().to_path_buf(), "patch-script");
    for index in 0..4u64 {
        let entry = format!("{}-{index}.11111111.js", cache.tag);
        store_entry(temp.path(), &entry, None).unwrap();
        std::fs::File::options()
            .append(true)
            .open(temp.path().join(format!("{entry}.meta.json")))
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_000 + index))
            .unwrap();
    }
    cache.prune_to(u64::MAX, 2);
    let mut left: Vec<String> = std::fs::read_dir(temp.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".meta.json"))
        .collect();
    left.sort();
    let tag = &cache.tag;
    assert_eq!(
        left,
        [
            format!("{tag}-2.11111111.js.meta.json"),
            format!("{tag}-3.11111111.js.meta.json"),
        ]
    );
}

#[test]
fn interception_covers_named_and_numeric_scripts() {
    let urls = |patterns: Value| -> Vec<String> {
        patterns
            .as_array()
            .unwrap()
            .iter()
            .map(|pattern| pattern["urlPattern"].as_str().unwrap().to_string())
            .collect()
    };
    let with_pet = urls(fetch_patterns(true, None));
    let without_pet = urls(fetch_patterns(false, None));
    assert!(with_pet.contains(&"app://*/assets/app-initial*".to_string()));
    assert!(with_pet.contains(&"app://*/assets/pets-settings*".to_string()));
    assert!(with_pet.contains(&NUMERIC_ASSET_URL_PATTERN.to_string()));
    assert!(with_pet.contains(&PET_SPRITE_URL_PATTERN.to_string()));
    assert!(!without_pet.iter().any(|url| url.contains("pets-settings")));
    assert!(!without_pet.contains(&PET_SPRITE_URL_PATTERN.to_string()));
    assert_eq!(
        with_pet.len(),
        without_pet.len() + PET_ASSET_PREFIXES.len() + 1
    );
    assert!(
        with_pet
            .iter()
            .filter(|pattern| *pattern == NUMERIC_ASSET_URL_PATTERN)
            .count()
            == 1
    );
}

#[test]
fn asset_scans_replace_the_numeric_wildcard_with_exact_chunks() {
    let urls = |patterns: Value| -> Vec<String> {
        patterns
            .as_array()
            .unwrap()
            .iter()
            .map(|pattern| pattern["urlPattern"].as_str().unwrap().to_string())
            .collect()
    };
    let scan = crate::renderer_asset_scan::AssetScan {
        items: Vec::new(),
        numeric_chunks: 9012,
        candidates: vec![
            "348410.ae8bb87271.js".to_string(),
            "async/24191.589dcc9878.js".to_string(),
            "async/e77f816560c6.css".to_string(),
        ],
    };
    let exact_patterns = fetch_patterns(false, Some(&scan));
    assert!(
        exact_patterns
            .as_array()
            .unwrap()
            .iter()
            .any(
                |pattern| pattern["urlPattern"] == "app://*/assets/async/e77f816560c6.css*"
                    && pattern["resourceType"] == "Stylesheet"
            )
    );
    let exact = urls(exact_patterns);
    assert!(exact.contains(&"app://*/assets/348410.ae8bb87271.js*".to_string()));
    assert!(exact.contains(&"app://*/assets/async/24191.589dcc9878.js*".to_string()));
    assert!(!exact.contains(&NUMERIC_ASSET_URL_PATTERN.to_string()));
    assert!(!exact.contains(&CSS_ASSET_URL_PATTERN.to_string()));
    assert!(exact.contains(&"app://*/assets/app-initial*".to_string()));

    let named = crate::renderer_asset_scan::AssetScan {
        items: Vec::new(),
        numeric_chunks: 0,
        candidates: Vec::new(),
    };
    assert_eq!(
        urls(fetch_patterns(false, Some(&named))).len(),
        PATCHABLE_ASSET_PREFIXES.len()
    );
}

#[test]
fn pet_sprites_are_identified_by_their_hashed_file_names() {
    for (url, pet) in [
        (
            "app://-/assets/hoots-spritesheet-v8.52075ad356.webp",
            "hoots",
        ),
        (
            "app://codex/assets/null-signal-spritesheet-v7.e7af0b42f5.webp?x=1",
            "null-signal",
        ),
    ] {
        assert_eq!(pet_sprite_id(url).as_deref(), Some(pet), "{url}");
    }
    for url in [
        "https://codex.example/assets/hoots-spritesheet-v8.52075ad356.webp",
        "app://-/assets/async/hoots-spritesheet-v8.52075ad356.webp",
        "app://-/assets/hoots-spritesheet-v8.webp",
        "app://-/assets/hoots-spritesheet-v8.52075ad356.png",
        "app://-/assets/Hoots-spritesheet-v8.52075ad356.webp",
        "app://-/assets/-spritesheet-v8.52075ad356.webp",
        "app://-/assets/hoots-spritesheet-vX.52075ad356.webp",
        "app://-/assets/bsod-spritesheet-v5.not-a-hash.webp",
    ] {
        assert_eq!(pet_sprite_id(url), None, "{url}");
    }
}

#[tokio::test]
async fn slim_pet_keeps_only_the_selected_pet_sprite() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("codex-home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        home.join(".codex-global-state.json"),
        r#"{"selected-avatar-id":"hoots"}"#,
    )
    .unwrap();
    let mut service = TestService::start_with(&temp.path().join("cache"), |context| {
        context.codex_home = Some(home.clone());
    })
    .await;
    service.answer_startup(json!([])).await;
    service.attach_page("s1", "main", "", true).await;
    let _ = service.expect("Runtime.runIfWaitingForDebugger").await;

    let selected = "app://-/assets/hoots-spritesheet-v8.52075ad356.webp";
    service.send(paused("s1", "r1", selected, false)).await;
    let pass = service.expect("Fetch.continueRequest").await;
    assert_eq!(pass["params"], json!({ "requestId": "r1" }));

    let other = "app://-/assets/dewey-spritesheet-v5.81cf696c13.webp";
    service.send(paused("s1", "r2", other, false)).await;
    let blocked = service.expect("Fetch.failRequest").await;
    assert_eq!(
        blocked["params"],
        json!({ "requestId": "r2", "errorReason": "BlockedByClient" })
    );

    std::fs::remove_file(home.join(".codex-global-state.json")).unwrap();
    let default = "app://-/assets/codex-spritesheet-v6.922b99db4b.webp";
    service.send(paused("s1", "r3", default, false)).await;
    assert_eq!(
        service.expect("Fetch.continueRequest").await["params"],
        json!({ "requestId": "r3" }),
        "without a saved choice Codex shows its default pet"
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(service.context.page_stats("main").unwrap().blocked, 1);
    service.finish().await;
}

#[tokio::test]
async fn late_asset_scans_narrow_interception_on_attached_pages() {
    let temp = tempfile::tempdir().unwrap();
    let (release, gate) = std::sync::mpsc::channel::<()>();
    let mut service = TestService::start_with(temp.path(), |context| {
        *context.pending_scan.get_mut().unwrap() = Some(tokio::task::spawn_blocking(move || {
            gate.recv().unwrap();
            Ok(crate::renderer_asset_scan::ScanOutcome {
                scan: crate::renderer_asset_scan::AssetScan {
                    items: Vec::new(),
                    numeric_chunks: 2,
                    candidates: vec!["async/24191.589dcc9878.js".to_string()],
                },
                cached: false,
                cache_write_error: None,
            })
        }));
    })
    .await;
    service.answer_startup(json!([])).await;
    service
        .send(json!({ "method": "Target.attachedToTarget", "params": {
            "sessionId": "s1", "waitingForDebugger": false,
            "targetInfo": { "targetId": "main", "type": "page", "url": "" }
        }}))
        .await;
    let broad = service.expect("Fetch.enable").await;
    assert!(
        broad["params"]["patterns"]
            .as_array()
            .unwrap()
            .iter()
            .any(|pattern| pattern["urlPattern"] == NUMERIC_ASSET_URL_PATTERN)
    );
    service.reply(&broad, json!({})).await;

    release.send(()).unwrap();
    let narrowed = service.expect("Fetch.enable").await;
    assert_eq!(narrowed["sessionId"], "s1");
    let patterns = narrowed["params"]["patterns"].as_array().unwrap();
    assert!(
        patterns
            .iter()
            .any(|pattern| pattern["urlPattern"] == "app://*/assets/async/24191.589dcc9878.js*")
    );
    assert!(
        !patterns
            .iter()
            .any(|pattern| pattern["urlPattern"] == NUMERIC_ASSET_URL_PATTERN)
    );
    service.reply(&narrowed, json!({})).await;
    service.finish().await;
}

#[test]
fn numeric_assets_require_bounded_hashed_chunk_names() {
    for url in [
        "app://-/assets/104974.1e9a7f6707.js",
        "app://codex/assets/async/634303.855e57c3e7.js?cache=1#loader",
        "app://-/assets/async/e77f816560c6.css",
        "app://-/assets/app-initial-90eb4239.css",
    ] {
        assert!(is_patchable_asset_url(url, false), "{url}");
    }
    assert!(is_patchable_asset_url(
        "app://-/assets/app-initial-90eb42395b7d.js",
        false
    ));
    assert!(is_patchable_asset_url(
        "app://-/assets/pets-settings-90eb42395b7d.js",
        true
    ));
    for url in [
        "https://codex.example/assets/async/634303.855e57c3e7.js",
        "app://-/assets/async/composer.855e57c3e7.js",
        "app://-/assets/async/634303.js",
        "app://-/assets/async/634303.not-a-hash.js",
        "app://-/assets/async/634303.855e57c3e7.mjs",
        "app://-/assets/async/634303.855e57c3e7.js.map",
        "app://-/assets/other/634303.855e57c3e7.js",
        "app://-/assets/634303.855e57c3e7.js/extra",
        "app://-/assets/12345678901.855e57c3e7.js",
        "app://-/assets/app-initial.css",
        "app://-/assets/async/not-a-hash.css",
    ] {
        assert!(!is_patchable_asset_url(url, true), "{url}");
    }
}

#[test]
fn page_patch_names_match_the_interception_list() {
    // 页面入口与 Fetch 名单必须一致：只拦不改浪费一次往返，只改不拦则补丁
    // 永远不会生效。
    let named = format!(
        "(?:(?:{})(?:[~-][^/]*)?)",
        PATCHABLE_ASSET_PREFIXES.join("|")
    );
    let pet = format!("(?:(?:{})(?:[~-][^/]*)?)", PET_ASSET_PREFIXES.join("|"));
    assert!(RENDERER_ASSET_PATCH_SCRIPT.contains(&named), "{named}");
    assert!(RENDERER_ASSET_PATCH_SCRIPT.contains(&pet), "{pet}");
}

#[test]
fn only_content_hashed_assets_are_cacheable() {
    for name in [
        "app-initial-90eb42395b7d.js",
        "app-primary~b4ce9e46.mjs",
        "general-settings-679bf39c78a4.js",
        "104974.1e9a7f6707.js",
        "634303.855e57c3e7.js",
        "e77f816560c6.css",
        "app-initial-90eb4239.css",
    ] {
        assert!(cacheable_asset_name(name), "{name}");
    }
    for name in [
        "app-initial.js",
        "app-initial-dev.js",
        "app-initial.css",
        "app-initial-dev.css",
        "634303.js",
        "634303.not-a-hash.js",
        "634303.855e57c3e7.js.map",
        "..-90eb42395b7d.js",
        "app initial-90eb42395b7d.js",
    ] {
        assert!(!cacheable_asset_name(name), "{name}");
    }
    let cache = PatchCache::new(PathBuf::from("/tmp"), "script");
    assert_eq!(
        cache.entry_name("app://-/assets/app-initial-90eb42395b7d.js?build=1#x"),
        Some(format!("{}-app-initial-90eb42395b7d.js", cache.tag))
    );
    assert_eq!(
        cache.entry_name("app://-/assets/async/634303.855e57c3e7.js?build=1#x"),
        Some(format!("{}-634303.855e57c3e7.js", cache.tag))
    );
}

#[tokio::test]
async fn cache_round_trips_and_rejects_truncated_bodies() {
    let temp = tempfile::tempdir().unwrap();
    let cache = PatchCache::new(temp.path().to_path_buf(), "script");
    let patched = "app://-/assets/app-shared-52443cbe9ac4.js";
    let unchanged = "app://-/assets/general-settings-20eab868ec75.js";
    let patch = StoredPatch {
        status: 200,
        headers: vec![json!({ "name": "Content-Type", "value": "text/javascript" })],
        body_base64: base64::engine::general_purpose::STANDARD.encode("patched()"),
    };
    cache.store(patched, Some(patch)).await;
    cache.store(unchanged, None).await;
    let Some(CachedAsset::Patched(hit)) = cache.load(patched).await else {
        panic!("patched entry should load");
    };
    assert_eq!(
        hit.body_base64,
        base64::engine::general_purpose::STANDARD.encode("patched()")
    );
    assert_eq!(hit.headers.len(), 1);
    assert!(matches!(
        cache.load(unchanged).await,
        Some(CachedAsset::Unchanged)
    ));
    // 另一个补丁版本看不到这些条目。
    let other = PatchCache::new(temp.path().to_path_buf(), "other script");
    assert!(other.load(patched).await.is_none());

    let body = temp.path().join(cache.entry_name(patched).unwrap());
    std::fs::write(&body, "patch").unwrap();
    assert!(cache.load(patched).await.is_none());
}

#[test]
fn prune_drops_other_versions_and_least_recently_used_entries() {
    let temp = tempfile::tempdir().unwrap();
    let cache = PatchCache::new(temp.path().to_path_buf(), "script");
    std::fs::write(temp.path().join("stale-app-initial-90eb42395b7d.js"), "x").unwrap();
    let big = "x".repeat(300);
    for (index, name) in ["a-11111111.js", "b-22222222.js", "c-33333333.js"]
        .iter()
        .enumerate()
    {
        let entry = format!("{}-{name}", cache.tag);
        let patch = StoredPatch {
            status: 200,
            headers: Vec::new(),
            body_base64: base64::engine::general_purpose::STANDARD.encode(&big),
        };
        store_entry(temp.path(), &entry, Some(patch)).unwrap();
        let used = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000 + index as u64);
        std::fs::File::options()
            .append(true)
            .open(temp.path().join(format!("{entry}.meta.json")))
            .unwrap()
            .set_modified(used)
            .unwrap();
    }
    cache.prune_to(600, usize::MAX);
    let mut left: Vec<String> = std::fs::read_dir(temp.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    left.sort();
    let tag = &cache.tag;
    assert_eq!(
        left,
        [
            format!("{tag}-c-33333333.js"),
            format!("{tag}-c-33333333.js.meta.json"),
        ]
    );
}

#[test]
fn rewritten_assets_drop_stale_framing_headers() {
    let headers = json!([
        { "name": "Content-Type", "value": "text/javascript" },
        { "name": "content-length", "value": "1234" },
        { "name": "ETag", "value": "\"abc\"" },
        { "name": "Content-Encoding", "value": "br" },
        { "value": "no-name-is-dropped" },
    ]);
    let kept = fresh_response_headers(headers.as_array().expect("头是数组"));
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0]["name"], "Content-Type");
}

#[tokio::test]
async fn unchanged_cache_hit_bypasses_exhausted_patch_permits() {
    let temp = tempfile::tempdir().unwrap();
    let mut service = TestService::start(temp.path()).await;
    service.answer_startup(json!([])).await;
    service.attach_page("s1", "main", "", true).await;
    let _ = service.expect("Runtime.runIfWaitingForDebugger").await;

    let unchanged_url = "app://-/assets/async/123456.855e57c3e7.js";
    service.context.cache.store(unchanged_url, None).await;
    assert!(service.context.cache.is_known_unchanged(unchanged_url));

    // 占满全部补丁并发许可，验证已知 Unchanged 资产仍可零等待放行。
    let permits_context = Arc::clone(&service.context);
    let _held = permits_context
        .permits
        .acquire_many(MAX_CONCURRENT_PATCHES as u32)
        .await
        .unwrap();
    service
        .send(paused("s1", "bypass-permits", unchanged_url, false))
        .await;
    let pass = service.expect("Fetch.continueRequest").await;
    assert_eq!(pass["params"], json!({ "requestId": "bypass-permits" }));
    tokio::time::sleep(Duration::from_millis(20)).await;
    let stats = service.context.page_stats("main").unwrap();
    assert_eq!(stats.cache_hits, 1);
    drop(_held);
    service.finish().await;
}

#[tokio::test]
async fn cache_writes_base64_and_reads_legacy_unencoded_entries() {
    let temp = tempfile::tempdir().unwrap();
    let cache = PatchCache::new(temp.path().to_path_buf(), "script");
    let modern_url = "app://-/assets/app-shared-52443cbe9ac4.js";
    cache
        .store(
            modern_url,
            Some(StoredPatch {
                status: 200,
                headers: Vec::new(),
                body_base64: base64::engine::general_purpose::STANDARD.encode("patched()"),
            }),
        )
        .await;
    let modern_name = cache.entry_name(modern_url).unwrap();
    let disk_body = std::fs::read_to_string(temp.path().join(&modern_name)).unwrap();
    assert_eq!(
        disk_body,
        base64::engine::general_purpose::STANDARD.encode("patched()")
    );
    let disk_meta: CacheMeta = serde_json::from_slice(
        &std::fs::read(temp.path().join(format!("{modern_name}.meta.json"))).unwrap(),
    )
    .unwrap();
    assert!(disk_meta.base64);
    let stale = temp.path().join("old-version.js");
    std::fs::write(&stale, "stale").unwrap();
    assert!(!cache.prune_if_due());
    assert!(stale.exists());

    // 兼容旧版未编码正文（meta.base64 缺省为 false）。
    let legacy_url = "app://-/assets/app-primary-90eb42395b7d.js";
    let legacy_name = cache.entry_name(legacy_url).unwrap();
    std::fs::write(temp.path().join(&legacy_name), b"legacy()").unwrap();
    std::fs::write(
        temp.path().join(format!("{legacy_name}.meta.json")),
        serde_json::to_vec(&json!({
            "unchanged": false,
            "status": 200,
            "headers": [],
            "length": 8
        }))
        .unwrap(),
    )
    .unwrap();
    let Some(CachedAsset::Patched(hit)) = cache.load(legacy_url).await else {
        panic!("legacy entry should load");
    };
    assert_eq!(
        hit.body_base64,
        base64::engine::general_purpose::STANDARD.encode("legacy()")
    );
}

#[test]
fn cache_read_skips_mtime_touch_before_threshold_and_updates_after() {
    let temp = tempfile::tempdir().unwrap();
    let cache = PatchCache::new(temp.path().to_path_buf(), "script");
    let url = "app://-/assets/async/634303.855e57c3e7.js";
    let name = cache.entry_name(url).unwrap();
    store_entry(temp.path(), &name, None).unwrap();
    let meta_path = temp.path().join(format!("{name}.meta.json"));

    let recent = SystemTime::now() - Duration::from_secs(60);
    std::fs::File::options()
        .append(true)
        .open(&meta_path)
        .unwrap()
        .set_modified(recent)
        .unwrap();
    let before = std::fs::metadata(&meta_path).unwrap().modified().unwrap();
    assert!(matches!(
        load_entry(temp.path(), &name),
        Some(CachedAsset::Unchanged)
    ));
    let after_recent = std::fs::metadata(&meta_path).unwrap().modified().unwrap();
    assert_eq!(after_recent, before);

    let stale = SystemTime::now() - (TOUCH_MIN_INTERVAL + Duration::from_secs(60));
    std::fs::File::options()
        .append(true)
        .open(&meta_path)
        .unwrap()
        .set_modified(stale)
        .unwrap();
    assert!(matches!(
        load_entry(temp.path(), &name),
        Some(CachedAsset::Unchanged)
    ));
    let after_stale = std::fs::metadata(&meta_path).unwrap().modified().unwrap();
    assert!(after_stale > stale + Duration::from_secs(3000));
}

#[test]
fn prune_preserves_in_flight_temp_files_for_current_tag_only() {
    let temp = tempfile::tempdir().unwrap();
    let cache = PatchCache::new(temp.path().to_path_buf(), "script");
    let tag = &cache.tag;
    let fresh_temp = format!(".{tag}-entry-11111111.js.codey-1234.tmp");
    let stale_temp = format!(".{tag}-stale-22222222.js.codey-5678.tmp");
    let other_tag_temp = ".other-entry-33333333.js.codey-9999.tmp";
    std::fs::write(temp.path().join(&fresh_temp), "fresh").unwrap();
    std::fs::write(temp.path().join(&stale_temp), "stale").unwrap();
    std::fs::write(temp.path().join(other_tag_temp), "other").unwrap();
    std::fs::File::options()
        .append(true)
        .open(temp.path().join(&stale_temp))
        .unwrap()
        .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(100))
        .unwrap();

    assert!(cache.prune_if_due());

    let left: Vec<String> = std::fs::read_dir(temp.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(left, [fresh_temp]);
}

#[tokio::test]
async fn detaching_a_session_immediately_fails_in_flight_patch_and_releases_slots_for_next_page() {
    let temp = tempfile::tempdir().unwrap();
    let mut service = TestService::start(temp.path()).await;
    service.answer_startup(json!([])).await;
    service.attach_page("s1", "main", "", true).await;
    let _ = service.expect("Runtime.runIfWaitingForDebugger").await;
    service.attach_page("s2", "next", "", true).await;
    let _ = service.expect("Runtime.runIfWaitingForDebugger").await;

    let url1 = "app://-/assets/async/101010.aaaaaaaa.js";
    let url2 = "app://-/assets/async/202020.bbbbbbbb.js";
    let url_next = "app://-/assets/async/303030.cccccccc.js";
    service.send(paused("s1", "r1", url1, true)).await;
    let body1 = service.expect("Fetch.getResponseBody").await;
    assert_eq!(body1["sessionId"], "s1");
    service.send(paused("s1", "r2", url2, true)).await;
    let _body2 = service.expect("Fetch.getResponseBody").await;
    // 第一个响应进入 Runtime.evaluate 后悬停，第二个停在 Fetch.getResponseBody。
    service
        .reply(&body1, json!({ "body": "old.sendMessageFromView" }))
        .await;
    let eval1 = service.expect("Runtime.evaluate").await;
    assert_eq!(eval1["sessionId"], "s1");

    service.send(paused("s2", "r-next", url_next, true)).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(100), service.recv())
            .await
            .is_err(),
        "s2 should wait while s1 holds both patch permits"
    );

    service
        .send(json!({
            "method": "Target.detachedFromTarget",
            "params": { "sessionId": "s1" }
        }))
        .await;

    let body_next = service.expect("Fetch.getResponseBody").await;
    assert_eq!(body_next["sessionId"], "s2");
    assert_eq!(body_next["params"]["requestId"], "r-next");
    service
        .reply(&body_next, json!({ "body": "old.sendMessageFromView" }))
        .await;
    let eval_next = service.expect("Runtime.evaluate").await;
    assert_eq!(eval_next["sessionId"], "s2");
    service
        .reply(
            &eval_next,
            json!({ "result": { "type": "object", "objectId": "obj-next" } }),
        )
        .await;
    let call_next = service.expect("Runtime.callFunctionOn").await;
    assert_eq!(call_next["sessionId"], "s2");
    service
        .reply(
            &call_next,
            json!({ "result": { "value": { "installed": true, "cachedFailures": 0, "patched": "next()", "logs": [] } } }),
        )
        .await;
    let fulfill_next = service.expect("Fetch.fulfillRequest").await;
    assert_eq!(fulfill_next["sessionId"], "s2");
    service.reply(&fulfill_next, json!({})).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(service.context.page_stats("next").unwrap().patched, 1);
    service.finish().await;
}

#[tokio::test]
async fn reused_patch_entry_does_not_retry_after_detached_session() {
    let temp = tempfile::tempdir().unwrap();
    let mut service = TestService::start(temp.path()).await;
    service.answer_startup(json!([])).await;
    service.attach_page("s1", "main", "", true).await;
    let _ = service.expect("Runtime.runIfWaitingForDebugger").await;
    service.attach_page("s2", "next", "", true).await;
    let _ = service.expect("Runtime.runIfWaitingForDebugger").await;

    let body_text = "old.sendMessageFromView";
    let url1 = "app://-/assets/async/111111.aaaaaaaa.js";
    service.send(paused("s1", "r1", url1, true)).await;
    let b1 = service.expect("Fetch.getResponseBody").await;
    service.reply(&b1, json!({ "body": body_text })).await;
    let eval1 = service.expect("Runtime.evaluate").await;
    service
        .reply(
            &eval1,
            json!({ "result": { "type": "object", "objectId": "obj-1" } }),
        )
        .await;
    let call1 = service.expect("Runtime.callFunctionOn").await;
    service
        .reply(
            &call1,
            json!({ "result": { "value": { "installed": true, "cachedFailures": 0, "patched": "p1()", "logs": [] } } }),
        )
        .await;
    let fulfill1 = service.expect("Fetch.fulfillRequest").await;
    service.reply(&fulfill1, json!({})).await;

    let url2 = "app://-/assets/async/222222.bbbbbbbb.js";
    let url3 = "app://-/assets/async/333333.cccccccc.js";
    let url_next = "app://-/assets/async/444444.dddddddd.js";
    service.send(paused("s1", "r2", url2, true)).await;
    let b2 = service.expect("Fetch.getResponseBody").await;
    service.reply(&b2, json!({ "body": body_text })).await;
    let reused_call = service.expect("Runtime.callFunctionOn").await;
    assert_eq!(reused_call["sessionId"], "s1");
    assert_eq!(reused_call["params"]["objectId"], "obj-1");
    service.send(paused("s1", "r3", url3, true)).await;
    let _b3 = service.expect("Fetch.getResponseBody").await;

    service.send(paused("s2", "r-next", url_next, true)).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(100), service.recv())
            .await
            .is_err(),
        "s2 should wait while s1 holds both patch permits"
    );

    service
        .send(json!({
            "method": "Target.detachedFromTarget",
            "params": { "sessionId": "s1" }
        }))
        .await;

    let body_next = service.expect("Fetch.getResponseBody").await;
    assert_eq!(body_next["sessionId"], "s2");
    assert_eq!(body_next["params"]["requestId"], "r-next");
    service
        .reply(&body_next, json!({ "body": body_text }))
        .await;
    let eval_next = service.expect("Runtime.evaluate").await;
    assert_eq!(eval_next["sessionId"], "s2");
    service
        .reply(
            &eval_next,
            json!({ "result": { "type": "object", "objectId": "obj-next" } }),
        )
        .await;
    let call_next = service.expect("Runtime.callFunctionOn").await;
    assert_eq!(call_next["sessionId"], "s2");
    service
        .reply(
            &call_next,
            json!({ "result": { "value": { "installed": true, "cachedFailures": 0, "patched": "next()", "logs": [] } } }),
        )
        .await;
    let fulfill_next = service.expect("Fetch.fulfillRequest").await;
    assert_eq!(fulfill_next["sessionId"], "s2");
    service.reply(&fulfill_next, json!({})).await;
    service.finish().await;
}
