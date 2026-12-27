//! `routePrefixes` of gateway accounts, end to end against two fake servers: a chat one without
//! prefixes and a video one that takes `/v1/videos`. The configs are written as JSON, the way a
//! user's file has them.

use bytes::Bytes;
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use teamproxy_core::config::TeamProxyConfig;
use teamproxy_core::tls::build_http_client;
use teamproxy_server::proxy::ProxyHandle;
use teamproxy_server::start_proxy_server;
use teamproxy_testkit::{closed_port, HANG_GUARD};
use tokio::net::TcpListener;

/// One request as a fake server got it.
#[derive(Clone)]
struct Got {
    target: String,
    content_type: String,
    body: Vec<u8>,
}

/// A fake server that answers every request with `status` and its own name.
struct Fake {
    name: &'static str,
    port: u16,
    got: Arc<Mutex<Vec<Got>>>,
    status: Arc<Mutex<StatusCode>>,
    task: tokio::task::JoinHandle<()>,
}

impl Fake {
    async fn start(name: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let got = Arc::new(Mutex::new(Vec::new()));
        let status = Arc::new(Mutex::new(StatusCode::OK));
        let (seen, answer) = (got.clone(), status.clone());
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (seen, answer) = (seen.clone(), answer.clone());
                tokio::spawn(async move {
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let (seen, answer) = (seen.clone(), answer.clone());
                        async move {
                            let target = req.uri().path_and_query().unwrap().to_string();
                            let content_type = req.headers().get("content-type");
                            let content_type =
                                content_type.map(|v| v.to_str().unwrap().to_string()).unwrap_or_default();
                            let body = req.into_body().collect().await?.to_bytes().to_vec();
                            seen.lock().unwrap().push(Got { target, content_type, body });
                            let status = *answer.lock().unwrap();
                            // The wait named is past the proxy's own backoff: a 5xx is answered at once.
                            let reply = Response::builder()
                                .status(status)
                                .header("content-type", "application/json")
                                .header("retry-after", "120");
                            let body = Bytes::from(json!({ "from": name }).to_string());
                            Ok::<_, hyper::Error>(reply.body(Full::new(body)).unwrap())
                        }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });
        Self { name, port, got, status, task }
    }

    fn answer(&self, status: u16) {
        *self.status.lock().unwrap() = StatusCode::from_u16(status).unwrap();
    }

    fn account(&self, routes: Value) -> Value {
        account(self.name, self.port, routes)
    }

    /// The targets it got since the last call.
    fn take(&self) -> Vec<String> {
        self.got.lock().unwrap().drain(..).map(|g| g.target).collect()
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn account(name: &str, port: u16, routes: Value) -> Value {
    let mut a = json!({
        "id": format!("acc-{name}"), "name": name, "type": "apikey", "provider": "gateway",
        "apiKey": format!("key-{name}"), "gatewayPreset": "custom", "enabled": true,
        "baseUrl": format!("http://127.0.0.1:{port}/v1"),
    });
    if !routes.is_null() {
        a["routePrefixes"] = routes;
    }
    a
}

struct Pool {
    proxy: ProxyHandle,
    client: reqwest::Client,
    _dir: tempfile::TempDir,
}

impl Pool {
    async fn start(accounts: Value) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let cfg: TeamProxyConfig = serde_json::from_value(json!({
            "provider": "gateway",
            "proxy": { "port": 0, "host": "127.0.0.1", "apiKey": "tc-routes" },
            "sharedByokConfig": dir.path().join("teamproxy-byok.json"),
            "activeWarmup": false,
            "overloadBackoffBaseMs": 50,
            "overloadBackoffCapMs": 50,
            "accounts": accounts,
        }))
        .unwrap();
        let proxy = start_proxy_server(cfg, None, false).await.unwrap();
        // One client: its kept-alive connection carries chat and video requests in turn.
        let client = build_http_client(Some(HANG_GUARD), false).unwrap();
        Self { proxy, client, _dir: dir }
    }

    async fn send(&self, method: Method, path: &str) -> (StatusCode, Value) {
        let mut req = self
            .client
            .request(method.clone(), format!("{}{path}", self.proxy.base_url()))
            .header("x-api-key", "tc-routes");
        if method == Method::POST {
            req = req.header("content-type", "application/json").body(r#"{"model":"m"}"#);
        }
        let resp = req.send().await.unwrap();
        let status = resp.status();
        (status, resp.json().await.unwrap())
    }

    async fn chat(&self) -> (StatusCode, Value) {
        self.send(Method::POST, "/v1/chat/completions").await
    }

    fn current(&self) -> Value {
        let current = self.proxy.account_manager.get_status(true)["currentAccount"].clone();
        assert!(current.is_string(), "some account is in use: {current}");
        current
    }

    async fn stop(self) {
        self.proxy.shutdown(Duration::from_secs(2)).await;
    }
}

fn message(answer: &Value) -> String {
    answer["error"]["message"].as_str().unwrap_or_default().to_string()
}

#[tokio::test]
async fn each_path_reaches_only_the_accounts_that_take_it() {
    let (video, chat) = (Fake::start("video").await, Fake::start("chat").await);
    // The video account comes first and is preferred: neither may matter to other paths.
    let mut first = video.account(json!(["/v1/videos"]));
    first["priority"] = json!(1);
    let pool = Pool::start(json!([first, chat.account(Value::Null)])).await;

    for (method, path, to) in [
        (Method::POST, "/v1/videos", "video"),
        (Method::GET, "/v1/videos/job-1", "video"),
        (Method::GET, "/v1/videos/job-1/content?variant=mp4", "video"),
        (Method::GET, "/v1/videos?limit=2", "video"),
        (Method::GET, "/v1//videos/", "video"),
        (Method::GET, "/v1/%76ideos/job-1", "video"),
        (Method::POST, "/v1/videosx", "chat"),
        (Method::GET, "/v1/chat?next=/v1/videos", "chat"),
        (Method::POST, "/v1/chat/completions", "chat"),
        (Method::GET, "/v1/models", "chat"),
        (Method::POST, "/v1", "chat"),
    ] {
        let (status, body) = pool.send(method, path).await;
        assert_eq!((status, &body["from"]), (StatusCode::OK, &json!(to)), "{path}");
        let (videos, chats) = (video.take().len(), chat.take().len());
        assert_eq!((videos, chats), if to == "video" { (1, 0) } else { (0, 1) }, "{path}");
    }

    // Measuring the pool sends neither of them anything.
    let (status, _) = pool.send(Method::POST, "/teamproxy/reload").await;
    assert_eq!(status, StatusCode::OK);
    assert!(video.take().is_empty() && chat.take().is_empty());
    pool.stop().await;
}

#[tokio::test]
async fn a_multipart_body_reaches_the_video_server_byte_for_byte() {
    let (video, chat) = (Fake::start("video").await, Fake::start("chat").await);
    let pool = Pool::start(json!([chat.account(Value::Null), video.account(json!(["/v1/videos"]))])).await;

    let mut body = b"--cut\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\n\xea\xb3\xa0\xec\x96\x91\r\n".to_vec();
    body.extend(b"--cut\r\nContent-Disposition: form-data; name=\"input_reference\"; filename=\"a.png\"\r\n\r\n");
    // Every byte value, line ends and invalid UTF-8 included, well past one read.
    body.extend((0..=255u8).cycle().take(300_000));
    body.extend(b"\r\n--cut--\r\n");
    let resp = pool
        .client
        .post(format!("{}/v1/videos", pool.proxy.base_url()))
        .header("content-type", "multipart/form-data; boundary=cut")
        .body(body.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let got = video.got.lock().unwrap().clone();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].content_type, "multipart/form-data; boundary=cut");
    assert!(got[0].body == body, "the body changed on the way");
    assert!(chat.take().is_empty());
    pool.stop().await;
}

#[tokio::test]
async fn a_failing_server_never_sends_its_requests_to_the_other_kind() {
    for failing in ["video", "chat"] {
        let own = if failing == "video" { "/v1/videos" } else { "/v1/chat/completions" };
        let other = if failing == "video" { "/v1/chat/completions" } else { "/v1/videos" };
        for status in [429, 500, 401] {
            for method in [Method::GET, Method::POST] {
                let (video, chat) = (Fake::start("video").await, Fake::start("chat").await);
                let accounts = json!([video.account(json!(["/v1/videos"])), chat.account(Value::Null)]);
                let pool = Pool::start(accounts).await;
                let (bad, good) = if failing == "video" { (&video, &chat) } else { (&chat, &video) };
                bad.answer(status);
                let case = format!("{failing} {method} {status}");

                let (got, _) = pool.send(method.clone(), own).await;
                assert_eq!(got.as_u16(), status, "{case}");
                assert_eq!(bad.take().len(), 1, "{case}");
                // Asked again: a limited account rests, and that is the answer.
                let (got, answer) = pool.send(method.clone(), own).await;
                assert_eq!(got.as_u16(), status, "{case}, again");
                if status == 429 {
                    assert!(message(&answer).contains("take this path"), "{case}: {answer}");
                    assert!(bad.take().is_empty(), "{case}: a resting account is left alone");
                }
                assert!(good.take().is_empty(), "{case}: leaked");

                let (got, body) = pool.send(Method::POST, other).await;
                assert_eq!((got, &body["from"]), (StatusCode::OK, &json!(good.name)), "{case}");
                pool.stop().await;
            }
        }
    }
}

#[tokio::test]
async fn an_unreachable_or_turned_off_account_is_told_and_not_replaced() {
    let (video, chat) = (Fake::start("video").await, Fake::start("chat").await);
    let videos = json!(["/v1/videos"]);

    let pool = Pool::start(json!([account("video", closed_port(), videos.clone()), chat.account(Value::Null)])).await;
    for method in [Method::GET, Method::POST] {
        assert_eq!(pool.send(method, "/v1/videos").await.0, StatusCode::BAD_GATEWAY);
    }
    assert!(chat.take().is_empty());
    assert_eq!(pool.chat().await.0, StatusCode::OK);
    assert_eq!(chat.take().len(), 1);
    pool.stop().await;

    let pool = Pool::start(json!([video.account(videos.clone()), account("chat", closed_port(), Value::Null)])).await;
    for method in [Method::GET, Method::POST] {
        assert_eq!(pool.send(method, "/v1/models").await.0, StatusCode::BAD_GATEWAY);
    }
    assert!(video.take().is_empty());
    pool.stop().await;

    // Turned off: its path stays its own, and the answer says so.
    for (off, own, other) in
        [("video", "/v1/videos", "/v1/models"), ("chat", "/v1/models", "/v1/videos")]
    {
        let mut accounts = json!([video.account(videos.clone()), chat.account(Value::Null)]);
        accounts[usize::from(off == "chat")]["enabled"] = json!(false);
        let pool = Pool::start(accounts).await;
        let (status, answer) = pool.send(Method::GET, own).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{off}: {answer}");
        assert!(message(&answer).contains("every account that takes this path is turned off"), "{answer}");
        assert_eq!(pool.send(Method::GET, other).await.0, StatusCode::OK, "{off}");
        assert_eq!(video.take().len() + chat.take().len(), 1, "{off}");
        pool.stop().await;
    }
}

#[tokio::test]
async fn video_requests_leave_the_account_in_use_alone() {
    let video = Fake::start("video").await;
    let (one, two) = (Fake::start("one").await, Fake::start("two").await);
    // `two` is preferred, so it is not merely the first in the list that stays in use.
    let mut preferred = two.account(Value::Null);
    preferred["priority"] = json!(1);
    let accounts = json!([video.account(json!(["/v1/videos"])), one.account(Value::Null), preferred]);
    let pool = Pool::start(accounts).await;

    assert_ne!(pool.current(), json!("video"), "before the first request");
    for round in 0..4 {
        assert_eq!(pool.send(Method::POST, "/v1/videos").await.1["from"], "video", "round {round}");
        assert_eq!(pool.current(), json!("two"), "round {round}, after a video");
        assert_eq!(pool.chat().await.1["from"], "two", "round {round}");
        assert_eq!(pool.current(), json!("two"), "round {round}, after a chat");
    }

    // An account kept to its paths cannot be chosen for everything; another one can.
    let (status, answer) = pool.send(Method::POST, "/teamproxy/accounts/1/use").await;
    assert_eq!((status, &answer["reason"]), (StatusCode::CONFLICT, &json!("route-only")), "{answer}");
    assert_eq!(pool.send(Method::POST, "/teamproxy/accounts/2/use").await.0, StatusCode::OK);
    assert_eq!(pool.send(Method::POST, "/v1/videos").await.1["from"], "video");
    assert_eq!(pool.chat().await.1["from"], "one");
    assert_eq!(pool.current(), json!("one"));
    pool.stop().await;
}

#[tokio::test]
async fn accounts_of_one_path_stand_in_for_each_other() {
    let (a, b, chat) = (Fake::start("a").await, Fake::start("b").await, Fake::start("chat").await);
    let routes = json!(["/v1/videos", "/v1/images"]);
    let accounts = json!([a.account(routes), chat.account(Value::Null), b.account(json!(["/v1/videos"]))]);
    let pool = Pool::start(accounts).await;
    a.answer(429);
    b.answer(200);
    // Whichever of the two is asked first, the request ends at b.
    assert_eq!(pool.send(Method::GET, "/v1/videos/x").await.1["from"], "b");
    // b does not take images: a's limit is the answer.
    assert_eq!(pool.send(Method::GET, "/v1/images/x").await.0, StatusCode::TOO_MANY_REQUESTS);
    b.answer(429);
    assert_eq!(pool.send(Method::GET, "/v1/videos/x").await.0, StatusCode::TOO_MANY_REQUESTS);
    assert!(chat.take().is_empty());
    pool.stop().await;
}

#[tokio::test]
async fn a_pool_of_routed_accounts_only_refuses_other_paths_by_name() {
    let video = Fake::start("video").await;
    let pool = Pool::start(json!([video.account(json!(["/v1/videos"]))])).await;
    assert_eq!(pool.send(Method::POST, "/v1/videos").await.0, StatusCode::OK);
    let (status, answer) = pool.chat().await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{answer}");
    assert!(message(&answer).contains("no account takes this path"), "{answer}");
    assert_eq!(video.take(), ["/v1/videos"]);
    pool.stop().await;
}

/// Without the setting (or with nothing in it) every account takes every path, as before.
#[tokio::test]
async fn accounts_without_prefixes_share_every_path() {
    for routes in [Value::Null, json!([]), json!(["", " / "])] {
        let (a, b) = (Fake::start("a").await, Fake::start("b").await);
        let mut preferred = a.account(routes.clone());
        preferred["priority"] = json!(1);
        let pool = Pool::start(json!([preferred, b.account(routes.clone())])).await;
        a.answer(429);
        for path in ["/v1/videos", "/v1/chat/completions"] {
            assert_eq!(pool.send(Method::POST, path).await.1["from"], "b", "{routes} {path}");
        }
        assert_eq!(a.take(), ["/v1/videos"], "{routes}: limited once, then left alone");
        assert_eq!(pool.current(), json!("b"), "{routes}");

        let (_, status) = pool.send(Method::GET, "/teamclaude/status").await;
        assert!(status["accounts"][0].get("routePrefixes").is_none(), "{status}");
        pool.stop().await;
    }
}

/// The BYOK address reaches the same accounts: the rule reads the path without its prefix.
#[tokio::test]
async fn byok_requests_follow_the_same_rule() {
    let (video, chat) = (Fake::start("video").await, Fake::start("chat").await);
    let pool = Pool::start(json!([chat.account(Value::Null), video.account(json!(["/v1/videos"]))])).await;
    let (_, byok) = pool.send(Method::POST, "/teamproxy/byok/enable").await;
    let key = byok["apiKey"].as_str().unwrap_or_else(|| panic!("{byok}")).to_string();
    for (path, to) in [("/byok/v1/videos", "video"), ("/byok/v1/chat/completions", "chat")] {
        let resp = pool
            .client
            .post(format!("{}{path}", pool.proxy.base_url()))
            .header("authorization", format!("Bearer {key}"))
            .header("content-type", "application/json")
            .body(r#"{"model":"m"}"#)
            .send()
            .await
            .unwrap();
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["from"], to, "{path}: {body}");
    }
    assert_eq!((video.take(), chat.take()), (vec!["/v1/videos".to_string()], vec!["/v1/chat/completions".to_string()]));
    pool.stop().await;
}
