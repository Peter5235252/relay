//! Bundled local models: auto-download and run Nemotron 3.5 Bolt E4B variants
//! so Relay works immediately without user configuration.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use tokio::io::AsyncWriteExt;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BundledVariant {
    Standard,
    Uncensored,
}

impl BundledVariant {
    pub const fn id(self) -> &'static str {
        match self {
            Self::Standard => "Nemotron-3.5-Bolt-E4B-Q4_K_M",
            Self::Uncensored => "Nemotron-3.5-Bolt-E4B-Uncensored-AD-Q4_K_M",
        }
    }
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Standard => "Nemotron 3.5 Bolt E4B (local, 4GB)",
            Self::Uncensored => "Nemotron 3.5 Bolt E4B Uncensored (local, ~5GB)",
        }
    }
    pub const fn tagline(self) -> &'static str {
        match self {
            Self::Standard => {
                "Bundled Nemotron 3.5 Bolt E4B · downloads & runs automatically (4-6GB VRAM)."
            }
            Self::Uncensored => {
                "Bundled uncensored/abliterated Nemotron 3.5 Bolt E4B (AtomicChat) · creative writing, fewer refusals (~5GB)."
            }
        }
    }
    pub const fn gguf_url(self) -> &'static str {
        match self {
            Self::Standard => {
                "https://huggingface.co/nvidia/NVIDIA-Nemotron-3.5-Bolt-E4B-4GB/resolve/main/Nemotron-3.5-Bolt-E4B-Q4_K_M.gguf"
            }
            Self::Uncensored => {
                "https://huggingface.co/AtomicChat/NVIDIA-Nemotron-3.5-Bolt-E4B-Uncensored-GGUF/resolve/main/NVIDIA-Nemotron-3.5-Bolt-E4B-Uncensored-AD-Q4_K_M/NVIDIA-Nemotron-3.5-Bolt-E4B-Uncensored-AD-Q4_K_M-00001-of-00001.gguf"
            }
        }
    }
    pub const fn gguf_name(self) -> &'static str {
        match self {
            Self::Standard => "Nemotron-3.5-Bolt-E4B-Q4_K_M.gguf",
            Self::Uncensored => {
                "NVIDIA-Nemotron-3.5-Bolt-E4B-Uncensored-AD-Q4_K_M-00001-of-00001.gguf"
            }
        }
    }
    pub const fn download_label(self) -> &'static str {
        match self {
            Self::Standard => "Nemotron 3.5 Bolt (4GB)",
            Self::Uncensored => "Nemotron 3.5 Bolt Uncensored (~5GB)",
        }
    }
    pub fn from_id(id: &str) -> Option<Self> {
        let id = id.trim();
        if id == Self::Standard.id()
            || id.eq_ignore_ascii_case("standard")
            || id.eq_ignore_ascii_case("base")
        {
            Some(Self::Standard)
        } else if id == Self::Uncensored.id()
            || id.eq_ignore_ascii_case("uncensored")
            || id.eq_ignore_ascii_case("abliterated")
        {
            Some(Self::Uncensored)
        } else {
            None
        }
    }
    pub fn from_model_slug(slug: &str) -> Option<Self> {
        let id = slug.strip_prefix("local/").unwrap_or(slug);
        Self::from_id(id)
    }
    pub const fn all() -> [Self; 2] {
        [Self::Standard, Self::Uncensored]
    }
}

pub const DEFAULT_VARIANT: BundledVariant = BundledVariant::Standard;
pub const PORT: u16 = 11435;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const LLAMA_ARCHIVE: &str = "llama-b12383-bin-ubuntu-vulkan-x64.tar.gz";
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
const LLAMA_ARCHIVE: &str = "llama-b12383-bin-ubuntu-arm64.tar.gz";
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
const LLAMA_ARCHIVE: &str = "llama-b12383-bin-macos-arm64.tar.gz";
#[cfg(all(target_os = "macos", target_arch = "x86_64"))]
const LLAMA_ARCHIVE: &str = "llama-b12383-bin-macos-x64.tar.gz";
#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
const LLAMA_ARCHIVE: &str = "llama-b12383-bin-win-vulkan-x64.zip";
#[cfg(all(target_os = "windows", target_arch = "aarch64"))]
const LLAMA_ARCHIVE: &str = "llama-b12383-bin-win-cpu-arm64.zip";
#[cfg(not(any(
    all(target_os = "linux", target_arch = "x86_64"),
    all(target_os = "linux", target_arch = "aarch64"),
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "macos", target_arch = "x86_64"),
    all(target_os = "windows", target_arch = "x86_64"),
    all(target_os = "windows", target_arch = "aarch64"),
)))]
const LLAMA_ARCHIVE: &str = "";

const LLAMA_URL_BASE: &str = "https://github.com/ggml-org/llama.cpp/releases/download/b12383";

fn llama_url() -> String {
    format!("{LLAMA_URL_BASE}/{LLAMA_ARCHIVE}")
}

#[derive(Clone, Debug, Default)]
pub struct BundledStatus {
    pub ready: bool,
    pub endpoint: Option<String>,
    pub active_variant: Option<String>,
    pub message: String,
    pub error: Option<String>,
    /// Download progress 0-100 when a download is in progress.
    pub progress: Option<u32>,
}

#[derive(Default)]
pub struct BundledState {
    pub status: BundledStatus,
    child: Option<Child>,
    /// Variant the spawned `child` was started with.
    child_variant: Option<BundledVariant>,
}

impl BundledState {
    pub fn status(&self) -> BundledStatus {
        self.status.clone()
    }
}

pub fn base_dir() -> Option<PathBuf> {
    relay_store::default_data_dir()
        .ok()
        .map(|d| d.join("bundled").join("nemotron35-bolt"))
}

fn model_path(dir: &Path, variant: BundledVariant) -> PathBuf {
    dir.join(variant.gguf_name())
}

/// On-disk GGUF path for a bundled variant, when a data directory is available.
pub fn model_path_for(variant: BundledVariant) -> Option<PathBuf> {
    base_dir().map(|dir| model_path(&dir, variant))
}

/// Whether the GGUF for a variant has already been downloaded.
pub fn downloaded(variant: BundledVariant) -> bool {
    model_path_for(variant).is_some_and(|path| path.exists())
}

/// Path to a usable `llama-server` binary, if one is installed.
pub fn llama_server_path() -> Option<PathBuf> {
    base_dir().and_then(|dir| find_llama_server(&dir))
}

/// Whether *some* server is already answering on the bundled port. It says
/// nothing about which model is loaded; use [`probe_running_variant`] before
/// sending a chat anywhere.
pub async fn probe_running() -> bool {
    probe_models(PORT).await.is_some()
}

/// Whether a healthy server on the bundled port is confirmed to be running
/// `variant`'s model. A server that names the other variant, or no known model
/// at all, does not count.
pub async fn probe_running_variant(variant: BundledVariant) -> bool {
    running_variant().await == Some(variant)
}

/// The variant the server on the bundled port reports serving, if it is
/// healthy and names one of the bundled models.
pub async fn running_variant() -> Option<BundledVariant> {
    variant_in_answer(&probe_models(PORT).await?)
}

/// Body of a healthy `GET /v1/models` answer on `port`, or `None` when nothing
/// healthy is listening there.
async fn probe_models(port: u16) -> Option<String> {
    let response = reqwest::Client::new()
        .get(format!("http://127.0.0.1:{port}/v1/models"))
        .timeout(Duration::from_secs(2))
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    Some(response.text().await.unwrap_or_default())
}

/// The bundled variant a `/v1/models` answer names, if any. llama-server
/// reports the model file it loaded, so the variant is recognized by its gguf
/// file name.
fn variant_in_answer(body: &str) -> Option<BundledVariant> {
    BundledVariant::all()
        .into_iter()
        .find(|variant| body.contains(variant.gguf_name()))
}

/// Whether a `/v1/models` answer confirms `variant` is the loaded model. An
/// answer naming only the other variant, or no bundled model at all (a custom
/// alias, another program), is not a confirmation.
fn models_answer_matches(body: &str, variant: BundledVariant) -> bool {
    variant_in_answer(body) == Some(variant)
}

/// Outcome of looking for a server that is already running on the port.
#[derive(Debug, PartialEq, Eq)]
enum Adoption {
    /// Nothing healthy is listening; the caller should start its own server.
    NotRunning,
    /// A healthy server for this variant is running and now backs the state.
    Reused,
    /// A healthy server is running but is not confirmed to serve this variant.
    WrongModel,
}

/// Reuse a healthy server that Relay did not start in this session (for
/// example one left running by an earlier session) instead of spawning a
/// second copy of the model. The state records no child for it, so closing
/// Relay never offers to shut it down.
async fn adopt_running(
    state: &Arc<Mutex<BundledState>>,
    variant: BundledVariant,
    port: u16,
) -> Adoption {
    let Some(body) = probe_models(port).await else {
        return Adoption::NotRunning;
    };
    let Ok(mut s) = state.lock() else {
        return Adoption::NotRunning;
    };
    if !models_answer_matches(&body, variant) {
        // Never leave a previous variant's endpoint looking usable for this one.
        s.status.ready = false;
        s.status.endpoint = None;
        s.status.active_variant = None;
        s.status.error = Some(format!(
            "Port {port} is already used by a local model server that is not running {}. \
             Stop it, then try again.",
            variant.display_name()
        ));
        s.status.message = "Bundled model failed to start".into();
        return Adoption::WrongModel;
    }
    s.status.ready = true;
    s.status.endpoint = Some(format!("http://127.0.0.1:{port}/v1"));
    s.status.active_variant = Some(variant.id().to_owned());
    s.status.message = format!("{} ready (already running)", variant.display_name());
    s.status.error = None;
    s.status.progress = None;
    Adoption::Reused
}

/// The variant of a `llama-server` this process spawned and that is still
/// alive, if any. `None` when no server was started here (including when one
/// was reused from an earlier session) or the spawned process already exited.
pub fn spawned_server(state: &Arc<Mutex<BundledState>>) -> Option<BundledVariant> {
    let mut s = state.lock().ok()?;
    let alive = matches!(s.child.as_mut()?.try_wait(), Ok(None));
    if alive { s.child_variant } else { None }
}

/// OpenAI-compatible endpoint used by the bundled server.
pub fn endpoint() -> String {
    format!("http://127.0.0.1:{PORT}/v1")
}

fn llama_dir(dir: &Path) -> PathBuf {
    dir.join("llama")
}

fn find_llama_server(dir: &Path) -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    let binary = "llama-server.exe";
    #[cfg(not(target_os = "windows"))]
    let binary = "llama-server";
    let candidates = [
        llama_dir(dir).join(binary),
        llama_dir(dir).join("bin").join(binary),
    ];
    for c in candidates {
        if c.exists() {
            return Some(c);
        }
    }
    if let Ok(rd) = std::fs::read_dir(llama_dir(dir)) {
        for e in rd.flatten() {
            let p = e.path();
            let c1 = p.join(binary);
            let c2 = p.join("bin").join(binary);
            if c1.exists() {
                return Some(c1);
            }
            if c2.exists() {
                return Some(c2);
            }
        }
    }
    let mut probe = Command::new(binary);
    probe
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        probe.creation_flags(CREATE_NO_WINDOW);
    }
    if probe.status().is_ok() {
        return Some(PathBuf::from("llama-server"));
    }
    None
}

async fn download_file(
    url: &str,
    dest: &Path,
    state: &Arc<Mutex<BundledState>>,
    label: &str,
) -> Result<(), String> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let tmp = dest.with_extension("part");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(7200))
        .build()
        .map_err(|e| e.to_string())?;
    let resp = client.get(url).send().await.map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("download failed: {}", resp.status()));
    }
    let total = resp.content_length().unwrap_or(0);
    let mut stream = resp.bytes_stream();
    let mut file = tokio::fs::File::create(&tmp)
        .await
        .map_err(|e| e.to_string())?;
    let mut downloaded: u64 = 0;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| e.to_string())?;
        file.write_all(&chunk).await.map_err(|e| e.to_string())?;
        downloaded += chunk.len() as u64;
        if let Ok(mut s) = state.lock() {
            if total > 0 {
                let pct = downloaded
                    .saturating_mul(100)
                    .checked_div(total)
                    .unwrap_or(0) as u32;
                s.status.progress = Some(pct);
                s.status.message = format!("Downloading {label}… {pct}%");
            } else {
                s.status.progress = None;
                s.status.message = format!("Downloading {label}… {} MB", downloaded / 1_000_000);
            }
        }
    }
    file.flush().await.map_err(|e| e.to_string())?;
    drop(file);
    std::fs::rename(&tmp, dest).map_err(|e| e.to_string())?;
    Ok(())
}

/// Extract the platform llama.cpp archive into the bundled directory.
fn extract_llama_archive(archive: &std::path::Path, dest: &std::path::Path) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        let file = std::fs::File::open(archive).map_err(|e| e.to_string())?;
        let mut zip = zip::ZipArchive::new(file).map_err(|e| e.to_string())?;
        zip.extract(dest).map_err(|e| e.to_string())?;
        Ok(())
    }
    #[cfg(not(target_os = "windows"))]
    {
        let file = std::fs::File::open(archive).map_err(|e| e.to_string())?;
        let gz = flate2::read::GzDecoder::new(file);
        let mut archive = tar::Archive::new(gz);
        archive.unpack(dest).map_err(|e| e.to_string())
    }
}

async fn ensure_llama_server(
    dir: &Path,
    state: &Arc<Mutex<BundledState>>,
) -> Result<PathBuf, String> {
    if LLAMA_ARCHIVE.is_empty() {
        return Err(format!(
            "Bundled local models are not available for this platform ({}-{}). Configure a local OpenAI-compatible endpoint instead.",
            std::env::consts::OS,
            std::env::consts::ARCH
        ));
    }
    if let Some(p) = find_llama_server(dir) {
        return Ok(p);
    }
    let ldir = llama_dir(dir);
    std::fs::create_dir_all(&ldir).map_err(|e| e.to_string())?;
    let archive_path = dir.join(LLAMA_ARCHIVE);
    if !archive_path.exists() {
        download_file(&llama_url(), &archive_path, state, "llama-server").await?;
    }
    if let Ok(mut s) = state.lock() {
        s.status.message = "Extracting llama-server…".to_owned();
        s.status.progress = None;
    }
    let archive_path2 = archive_path.clone();
    let ldir2 = ldir.clone();
    tokio::task::spawn_blocking(move || extract_llama_archive(&archive_path2, &ldir2))
        .await
        .map_err(|e| e.to_string())??;
    if let Some(p) = find_llama_server(dir) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755));
        }
        return Ok(p);
    }
    Err("llama-server not found after extraction".to_owned())
}

/// Wait for the server this process just spawned to serve `variant`. Gives up
/// early when the spawned process exits (for example because another server
/// already owns the port), so a foreign server is never mistaken for ours.
async fn wait_for_server(state: &Arc<Mutex<BundledState>>, variant: BundledVariant) -> bool {
    for _ in 0..180 {
        let alive = state
            .lock()
            .ok()
            .and_then(|mut s| s.child.as_mut().map(|c| matches!(c.try_wait(), Ok(None))))
            .unwrap_or(false);
        if !alive {
            return false;
        }
        if let Some(body) = probe_models(PORT).await
            && models_answer_matches(&body, variant)
        {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    false
}

pub fn stop_child(state: &Arc<Mutex<BundledState>>) {
    if let Ok(mut s) = state.lock() {
        if let Some(mut c) = s.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        s.child_variant = None;
        s.status.ready = false;
        s.status.endpoint = None;
        s.status.active_variant = None;
    }
}

pub async fn ensure_ready(
    state: Arc<Mutex<BundledState>>,
    variant: BundledVariant,
    context_size: u32,
) {
    // If already ready with requested variant, nothing to do.
    if let Ok(s) = state.lock()
        && s.status.ready
        && s.status.active_variant.as_deref() == Some(variant.id())
    {
        return;
    }
    // Stop existing server if switching or not ready.
    stop_child(&state);

    // A healthy server from an earlier session owns the port: reuse it rather
    // than loading the model a second time.
    if adopt_running(&state, variant, PORT).await != Adoption::NotRunning {
        return;
    }

    let Some(dir) = base_dir() else {
        if let Ok(mut s) = state.lock() {
            s.status.error = Some("No data dir".into());
        }
        return;
    };
    if let Err(e) = std::fs::create_dir_all(&dir) {
        if let Ok(mut s) = state.lock() {
            s.status.error = Some(e.to_string());
        }
        return;
    }
    let mp = model_path(&dir, variant);
    if let Ok(mut s) = state.lock() {
        s.status.message = format!("Preparing {}…", variant.display_name());
        s.status.error = None;
        s.status.progress = None;
    }

    if !mp.exists()
        && let Err(e) =
            download_file(variant.gguf_url(), &mp, &state, variant.download_label()).await
    {
        if let Ok(mut s) = state.lock() {
            s.status.error = Some(e);
            s.status.message = "Bundled model download failed".into();
        }
        return;
    }
    let server = match ensure_llama_server(&dir, &state).await {
        Ok(p) => p,
        Err(e) => {
            if let Ok(mut s) = state.lock() {
                s.status.error = Some(e);
                s.status.message = "Could not prepare llama-server".into();
            }
            return;
        }
    };

    if let Ok(mut s) = state.lock() {
        s.status.message = format!("Starting {}…", variant.display_name());
    }

    let mut cmd = Command::new(&server);
    cmd.arg("-m")
        .arg(&mp)
        .arg("--host")
        .arg("127.0.0.1")
        .arg("--port")
        .arg(PORT.to_string())
        .arg("-c")
        .arg(context_size.to_string())
        .arg("-ngl")
        .arg("99")
        .arg("--jinja")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // Keep the helper completely invisible: no console window flash on Windows.
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    match cmd.spawn() {
        Ok(child) => {
            if let Ok(mut s) = state.lock() {
                s.child = Some(child);
                s.child_variant = Some(variant);
            }
        }
        Err(e) => {
            if let Ok(mut s) = state.lock() {
                s.status.error = Some(e.to_string());
                s.status.message = "Failed to start llama-server".into();
            }
            return;
        }
    }

    if wait_for_server(&state, variant).await {
        let endpoint = format!("http://127.0.0.1:{PORT}/v1");
        if let Ok(mut s) = state.lock() {
            s.status.ready = true;
            s.status.endpoint = Some(endpoint);
            s.status.active_variant = Some(variant.id().to_owned());
            s.status.message = format!("{} ready", variant.display_name());
            s.status.error = None;
            s.status.progress = None;
        }
    } else {
        if let Ok(mut s) = state.lock() {
            s.status.error = Some("Server did not become ready".into());
            s.status.message = "Bundled model failed to start".into();
        }
    }
}

// Back-compat convenience for callers expecting old API.
pub const MODEL_ID: &str = "Nemotron-3.5-Bolt-E4B-Q4_K_M";
pub const DISPLAY_NAME: &str = "Nemotron 3.5 Bolt E4B (local, 4GB)";

pub async fn ensure_ready_default(state: Arc<Mutex<BundledState>>, context_size: u32) {
    ensure_ready(state, DEFAULT_VARIANT, context_size).await;
}

pub fn stop(state: &Arc<Mutex<BundledState>>) {
    stop_child(state);
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// Serve `body` with the given status line to every connection.
    async fn fake_server(status: &'static str, body: &'static str) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let mut buffer = [0_u8; 1024];
                let _ = socket.read(&mut buffer).await;
                let reply = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(reply.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        port
    }

    fn free_port() -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        listener.local_addr().expect("addr").port()
    }

    fn answer_naming(variant: BundledVariant) -> String {
        format!(r#"{{"data":[{{"id":"/m/{}"}}]}}"#, variant.gguf_name())
    }

    #[test]
    fn models_answer_confirms_only_the_named_variant() {
        for (running, other) in [
            (BundledVariant::Standard, BundledVariant::Uncensored),
            (BundledVariant::Uncensored, BundledVariant::Standard),
        ] {
            let body = answer_naming(running);
            assert!(models_answer_matches(&body, running));
            assert!(!models_answer_matches(&body, other));
        }
    }

    #[test]
    fn models_answer_without_a_bundled_model_is_not_confirmed() {
        for variant in BundledVariant::all() {
            assert!(!models_answer_matches(
                r#"{"data":[{"id":"custom"}]}"#,
                variant
            ));
            assert!(!models_answer_matches("", variant));
        }
    }

    #[test]
    fn variant_in_answer_names_the_running_variant() {
        assert_eq!(
            variant_in_answer(&answer_naming(BundledVariant::Uncensored)),
            Some(BundledVariant::Uncensored)
        );
        assert_eq!(
            variant_in_answer(&answer_naming(BundledVariant::Standard)),
            Some(BundledVariant::Standard)
        );
        assert_eq!(variant_in_answer("{}"), None);
    }

    #[tokio::test]
    async fn healthy_server_is_reused_without_a_child() {
        let body = Box::leak(answer_naming(BundledVariant::Standard).into_boxed_str());
        let port = fake_server("200 OK", body).await;
        let state = Arc::new(Mutex::new(BundledState::default()));
        let outcome = adopt_running(&state, BundledVariant::Standard, port).await;
        assert_eq!(outcome, Adoption::Reused);
        let status = state.lock().expect("lock").status();
        assert!(status.ready);
        assert_eq!(
            status.endpoint.as_deref(),
            Some(format!("http://127.0.0.1:{port}/v1").as_str())
        );
        assert_eq!(
            status.active_variant.as_deref(),
            Some(BundledVariant::Standard.id())
        );
        // Not spawned here, so closing Relay must not offer to stop it.
        assert_eq!(spawned_server(&state), None);
    }

    #[tokio::test]
    async fn server_with_the_other_model_is_not_adopted() {
        let port = fake_server(
            "200 OK",
            "{\"data\":[{\"id\":\"NVIDIA-Nemotron-3.5-Bolt-E4B-Uncensored-AD-Q4_K_M-00001-of-00001.gguf\"}]}",
        )
        .await;
        let state = Arc::new(Mutex::new(BundledState::default()));
        // A stale "ready for Standard" must not survive the refusal.
        {
            let mut s = state.lock().expect("lock");
            s.status.ready = true;
            s.status.endpoint = Some(format!("http://127.0.0.1:{port}/v1"));
            s.status.active_variant = Some(BundledVariant::Standard.id().to_owned());
        }
        let outcome = adopt_running(&state, BundledVariant::Standard, port).await;
        assert_eq!(outcome, Adoption::WrongModel);
        let status = state.lock().expect("lock").status();
        assert!(!status.ready);
        assert!(status.endpoint.is_none() && status.active_variant.is_none());
        assert!(status.error.is_some());
    }

    #[tokio::test]
    async fn server_naming_no_bundled_model_is_not_adopted() {
        let port = fake_server("200 OK", r#"{"data":[{"id":"alias"}]}"#).await;
        let state = Arc::new(Mutex::new(BundledState::default()));
        let outcome = adopt_running(&state, BundledVariant::Standard, port).await;
        assert_eq!(outcome, Adoption::WrongModel);
        assert!(!state.lock().expect("lock").status().ready);
    }

    #[tokio::test]
    async fn adopting_the_other_variants_server_is_refused_both_ways() {
        for (running, wanted) in [
            (BundledVariant::Standard, BundledVariant::Uncensored),
            (BundledVariant::Uncensored, BundledVariant::Standard),
        ] {
            let body = Box::leak(answer_naming(running).into_boxed_str());
            let port = fake_server("200 OK", body).await;
            let state = Arc::new(Mutex::new(BundledState::default()));
            assert_eq!(
                adopt_running(&state, wanted, port).await,
                Adoption::WrongModel
            );
            assert_eq!(adopt_running(&state, running, port).await, Adoption::Reused);
        }
    }

    #[tokio::test]
    async fn unhealthy_or_absent_server_is_not_reused() {
        let state = Arc::new(Mutex::new(BundledState::default()));
        let loading = fake_server("503 Service Unavailable", "{}").await;
        assert_eq!(
            adopt_running(&state, BundledVariant::Standard, loading).await,
            Adoption::NotRunning
        );
        assert_eq!(
            adopt_running(&state, BundledVariant::Standard, free_port()).await,
            Adoption::NotRunning
        );
        assert!(!state.lock().expect("lock").status().ready);
    }

    #[cfg(unix)]
    #[test]
    fn spawned_server_tracks_a_live_child_and_stop_clears_it() {
        let state = Arc::new(Mutex::new(BundledState::default()));
        assert_eq!(spawned_server(&state), None);
        let child = Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn sleep");
        {
            let mut s = state.lock().expect("lock");
            s.child = Some(child);
            s.child_variant = Some(BundledVariant::Standard);
        }
        assert_eq!(spawned_server(&state), Some(BundledVariant::Standard));
        stop(&state);
        assert_eq!(spawned_server(&state), None);
    }

    #[cfg(unix)]
    #[test]
    fn spawned_server_ignores_an_exited_child() {
        let state = Arc::new(Mutex::new(BundledState::default()));
        let mut child = Command::new("true").spawn().expect("spawn true");
        child.wait().expect("wait");
        {
            let mut s = state.lock().expect("lock");
            s.child = Some(child);
            s.child_variant = Some(BundledVariant::Standard);
        }
        assert_eq!(spawned_server(&state), None);
    }
}
