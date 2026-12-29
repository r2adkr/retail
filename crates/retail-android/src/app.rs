//! What the app calls (`Native.java`). Everything but `state` and `labels`
//! may take seconds, so the app calls from threads of its own.

use std::fs::File;
use std::io::{self, Write};
use std::net::Ipv4Addr;
use std::os::fd::{FromRawFd, OwnedFd, RawFd};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use jni_sys::{JNIEnv, jboolean, jbyteArray, jclass, jint, jlong};
use retail_client::i18n::{self, tr, trf};
use retail_client::send::{self, Step};
use retail_proto::api::{
    ApiError, FailReason, PrefsRequest, StatusResponse, TrustAction, UpRequest,
};
use serde_json::{Value, json};

use crate::android::{App, Wanted};
use crate::backend::{Backend, Options};
use crate::jni::{self, Java};
use crate::view::{self, Transfer};

struct Engine {
    runtime: tokio::runtime::Runtime,
    backend: Arc<Backend>,
}

static ENGINE: OnceLock<Engine> = OnceLock::new();
static TRANSFERS: Mutex<Vec<Transfer>> = Mutex::new(Vec::new());

fn transfers() -> MutexGuard<'static, Vec<Transfer>> {
    TRANSFERS.lock().unwrap_or_else(PoisonError::into_inner)
}

fn engine() -> Result<&'static Engine> {
    ENGINE.get().context("retail has not started")
}

struct Phone(Java);

impl App for Phone {
    fn open(&self, wanted: &Wanted) -> io::Result<OwnedFd> {
        let routes: Vec<String> = wanted.routes.iter().map(|r| r.to_string()).collect();
        let fd = self.0.open(
            &json!({
                "ip": wanted.ip.to_string(),
                "mesh": wanted.mesh.to_string(),
                "mtu": wanted.mtu,
                "exit": wanted.exit,
                "routes": routes,
            })
            .to_string(),
        )?;
        if fd < 0 {
            return Err(io::Error::other(tr(
                "Android did not allow the VPN. Press Connect and allow it.",
            )));
        }
        tracing::info!(exit = wanted.exit, routes = routes.len(), "tunnel opened");
        // SAFETY: detached on the Java side, so it is ours to close
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    fn protect(&self, socket: RawFd) -> bool {
        self.0.protect(socket)
    }
}

/// Android's log (`adb logcat -s retail`)
#[derive(Clone, Copy)]
struct Logcat;

#[link(name = "log")]
unsafe extern "C" {
    fn __android_log_write(
        priority: i32,
        tag: *const std::ffi::c_char,
        text: *const std::ffi::c_char,
    ) -> i32;
}

impl Write for Logcat {
    fn write(&mut self, line: &[u8]) -> io::Result<usize> {
        const INFO: i32 = 4;
        let text: Vec<u8> = line
            .iter()
            .copied()
            .filter(|b| !matches!(b, 0 | b'\n'))
            .collect();
        let text = std::ffi::CString::new(text).unwrap_or_default();
        // SAFETY: terminated strings
        unsafe { __android_log_write(INFO, c"retail".as_ptr(), text.as_ptr()) };
        Ok(line.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn start(java: Java, dir: PathBuf) -> Result<()> {
    if ENGINE.get().is_some() {
        return Ok(());
    }
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    let _ = tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .without_time()
                .with_writer(|| Logcat),
        )
        .with(
            tracing_subscriber::filter::Targets::new().with_target("retail", tracing::Level::INFO),
        )
        .try_init();
    std::panic::set_hook(Box::new(|info| tracing::error!("panic: {info}")));
    let _ = rustls::crypto::ring::default_provider().install_default();
    crate::android::set_app(Box::new(Phone(java)));

    std::fs::create_dir_all(&dir).context("making the app's folder")?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let backend = {
        let _inside = runtime.enter();
        let backend = Arc::new(Backend::new(Options {
            state_dir: dir,
            listen_port: retail_proto::DEFAULT_WG_PORT,
            tun_name: None,
            memory_limit_mb: None,
        })?);
        backend.spawn_supervisor();
        backend.spawn_exit_retry();
        backend.spawn_usage();
        backend
    };
    let _ = ENGINE.set(Engine { runtime, backend });
    Ok(())
}

/// As the local API answers: with why the server was not reached
fn worded(e: anyhow::Error) -> String {
    let reason = Some(crate::failure::classify(&e)).filter(|r| *r != FailReason::Other);
    let error = ApiError {
        error: format!("{e:#}"),
        reason,
        detail: None,
    };
    retail_client::local::api_error(&serde_json::to_vec(&error).unwrap_or_default(), 400)
}

async fn call(b: &Arc<Backend>, request: &Value) -> Result<()> {
    let text = |name: &str| request[name].as_str().unwrap_or_default().trim();
    match text("op") {
        "join" => {
            let code = text("code");
            if !code.starts_with("retail1") {
                bail!("not a retail invite code");
            }
            let name = Some(text("name").to_string()).filter(|n| !n.is_empty());
            b.up(UpRequest {
                invite: Some(code.to_string()),
                hostname: name,
                ..UpRequest::default()
            })
            .await
        }
        "connect" => {
            let server = b.status().await.server.context("not registered")?;
            b.up(UpRequest {
                server,
                ..UpRequest::default()
            })
            .await
        }
        // The system started the app: only what was on comes back
        "resume" => b.start_if_wanted().await,
        "disconnect" => b.down().await,
        "logout" => b.logout().await,
        "switch" => b.switch_server(text("server")).await,
        "forget" => b.forget_server(text("server")).await,
        "exit" => {
            let exit_node = Some(text("key").to_string());
            b.set_prefs(
                PrefsRequest {
                    exit_node,
                    ..PrefsRequest::default()
                },
                false,
            )
            .await
        }
        "wake" => b.wake(text("key")).await.map(|_| ()),
        "decline" => {
            b.decline_file(request["id"].as_u64().unwrap_or_default());
            Ok(())
        }
        "trust" => {
            let action: TrustAction =
                serde_json::from_value(request["action"].clone()).context("unknown answer")?;
            b.trust(action).await
        }
        "clear" => {
            transfers().retain(|t| !t.finished);
            Ok(())
        }
        "check" => b.updater.check().await,
        op => bail!("unknown request {op}"),
    }
}

/// Nothing may unwind into Java
fn guarded(f: impl FnOnce() -> Result<Value>) -> String {
    let result = catch_unwind(AssertUnwindSafe(f))
        .unwrap_or_else(|_| Err(anyhow::anyhow!("an internal error (see the log)")));
    match result {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("{e:#}");
            json!({"error": worded(e)})
        }
    }
    .to_string()
}

/// `null` where there is no error
fn done(r: Result<()>) -> Result<Value> {
    r.map(|()| json!({}))
}

/// Starts the engine in `dir`; the language is a tag such as `ko-KR`
#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_dev_retail_Native_start(
    env: *mut JNIEnv,
    class: jclass,
    dir: jbyteArray,
    language: jbyteArray,
) -> jbyteArray {
    // SAFETY: called by Java, with what it handed over
    unsafe {
        let (dir, language) = (jni::text(env, dir), jni::text(env, language));
        i18n::set(i18n::LangPref::parse(&language).unwrap_or(i18n::LangPref::En));
        let java = Java::new(env, class);
        let r = guarded(|| done(start(java.context("the app's methods")?, dir.into())));
        jni::array(env, &r)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_dev_retail_Native_labels(
    env: *mut JNIEnv,
    _class: jclass,
) -> jbyteArray {
    // SAFETY: called by Java
    unsafe { jni::array(env, &view::labels().to_string()) }
}

fn status() -> Result<StatusResponse> {
    let e = engine()?;
    Ok(e.runtime.block_on(e.backend.status()))
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_dev_retail_Native_state(
    env: *mut JNIEnv,
    _class: jclass,
) -> jbyteArray {
    let r = guarded(|| {
        let s = status()?;
        let t = transfers().clone();
        Ok(view::state(&s, &t))
    });
    // SAFETY: called by Java
    unsafe { jni::array(env, &r) }
}

/// Waits until another device offers a file
#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_dev_retail_Native_waitForFile(
    _env: *mut JNIEnv,
    _class: jclass,
) {
    let _ = catch_unwind(|| {
        if let Ok(e) = engine() {
            e.runtime.block_on(e.backend.file_offered());
        }
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_dev_retail_Native_call(
    env: *mut JNIEnv,
    _class: jclass,
    request: jbyteArray,
) -> jbyteArray {
    // SAFETY: called by Java, with what it handed over
    let request = unsafe { jni::text(env, request) };
    let r = guarded(|| {
        let request: Value = serde_json::from_str(&request).context("bad request")?;
        let e = engine()?;
        done(e.runtime.block_on(call(&e.backend, &request)))
    });
    // SAFETY: called by Java
    unsafe { jni::array(env, &r) }
}

/// Shows a transfer while it runs, and how it ended after that
struct Shown(u64);

impl Shown {
    fn new(text: String, total: u64) -> Shown {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut all = transfers();
        // The list is not a history
        while all.len() >= 20 {
            let Some(old) = all.iter().position(|t| t.finished) else {
                break;
            };
            all.remove(old);
        }
        all.push(Transfer {
            id,
            text,
            done: 0,
            total,
            finished: false,
            failed: false,
        });
        Shown(id)
    }

    fn change(&self, f: impl FnOnce(&mut Transfer)) {
        if let Some(t) = transfers().iter_mut().find(|t| t.id == self.0) {
            f(t);
        }
    }

    fn end(&self, text: &str, failed: bool) {
        self.change(|t| {
            t.text = text.to_string();
            t.finished = true;
            t.failed = failed;
        });
    }
}

/// Sends what `fd` reads, which it closes
#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_dev_retail_Native_send(
    env: *mut JNIEnv,
    _class: jclass,
    request: jbyteArray,
    fd: jint,
    size: jlong,
) -> jbyteArray {
    // SAFETY: called by Java, with what it handed over: the descriptor is
    // detached there
    let (request, mut file) = unsafe { (jni::text(env, request), File::from_raw_fd(fd)) };
    let r = guarded(|| {
        let request: Value = serde_json::from_str(&request).context("bad request")?;
        let text = |name: &str| request[name].as_str().unwrap_or_default();
        let (name, device) = (text("name"), text("device"));
        let ip: Ipv4Addr = text("ip").parse().context("bad address")?;
        let args: [(&str, &dyn std::fmt::Display); 2] = [("name", &name), ("device", &device)];
        let total = size.max(0) as u64;
        let shown = Shown::new(trf("Waiting for {device} to accept {name}…", &args), total);
        let mut going = false;
        let result = send::send_from(ip, name, &mut file, total, &mut |step| {
            shown.change(|t| match step {
                Step::Sending { done, .. } => {
                    if !std::mem::replace(&mut going, true) {
                        t.text = trf("Sending {name} to {device}…", &args);
                    }
                    t.done = done;
                }
                _ => {
                    going = false;
                    t.text = trf("Connection lost. Trying to go on sending {name}…", &args);
                }
            })
        });
        let (text, failed) = send::outcome(name, device, &result);
        shown.end(&text, failed);
        Ok(json!({"text": text, "failed": failed}))
    });
    // SAFETY: called by Java
    unsafe { jni::array(env, &r) }
}

/// Accepts an offered file and writes it to `fd`, which it closes. `unasked`:
/// the user was not asked, so the texts name the device.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_dev_retail_Native_receive(
    env: *mut JNIEnv,
    _class: jclass,
    id: jlong,
    fd: jint,
    unasked: jboolean,
) -> jbyteArray {
    // SAFETY: called by Java, which detached the descriptor
    let mut file = unsafe { File::from_raw_fd(fd) };
    let r = guarded(|| {
        let e = engine()?;
        e.runtime.block_on(async {
            let (offer, body) = match e.backend.accept_file(id as u64) {
                Ok(o) => o,
                Err(e) => {
                    tracing::warn!("{e:#}");
                    let text = tr("That file is no longer offered.");
                    return Ok(json!({"text": text, "failed": true}));
                }
            };
            let name = offer.name.as_str();
            let from = unasked.then_some(offer.from.as_str());
            let shown = Shown::new(view::receiving(name, from), offer.size);
            let result = async {
                let (mut body, mut done) = (body.into_data_stream(), 0u64);
                while let Some(bytes) = body.next().await {
                    let bytes = bytes.map_err(|_| tr("the sender stopped").to_string())?;
                    // On the thread Java called from, which waits anyway
                    file.write_all(&bytes).map_err(|e| e.to_string())?;
                    done += bytes.len() as u64;
                    shown.change(|t| t.done = done);
                }
                e.backend.file_saved(id as u64);
                Ok::<(), String>(())
            }
            .await;
            let (text, failed) = match result {
                Ok(()) => (view::saved(name, from), false),
                Err(e) => (view::not_saved(name, &e), true),
            };
            shown.end(&text, failed);
            Ok(json!({"text": text, "failed": failed, "transfer": shown.0}))
        })
    });
    // SAFETY: called by Java
    unsafe { jni::array(env, &r) }
}

/// Android did not store the file of the offer `id`. The sender is told if it
/// still waits; `transfer` is the one that seemed to end well, or 0.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_dev_retail_Native_notSaved(
    env: *mut JNIEnv,
    _class: jclass,
    id: jlong,
    transfer: jlong,
    name: jbyteArray,
    error: jbyteArray,
) -> jbyteArray {
    // SAFETY: called by Java, with what it handed over
    let (name, error) = unsafe { (jni::text(env, name), jni::text(env, error)) };
    let r = guarded(|| {
        let e = engine()?;
        let _inside = e.runtime.enter();
        e.backend.decline_file(id as u64);
        let text = view::not_saved(&name, &error);
        let shown = match transfer {
            0 => Shown::new(String::new(), 0),
            t => Shown(t as u64),
        };
        shown.end(&text, true);
        Ok(json!({"text": text, "failed": true}))
    });
    // SAFETY: called by Java
    unsafe { jni::array(env, &r) }
}
