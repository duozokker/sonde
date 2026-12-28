//! `sonde bench`. The file shape is what `trailer/contact.blood` reads:
//! `{"status":"measured","measurements":{"<name>":{"value":…,"samples":…}}}`.
//! A figure that could not be measured is `null`, never a guess.

use serde::Serialize;
use serde_json::{Value, json};
use sonde_proto::{
    CreateSessionRequest, ExtractFormat, ExtractOptions, ExtractRequest, PageAction,
    PageActionRequest, SearchRequest, SondeError, SondeResult, SondeRuntime, Url, Utc,
};
use std::{collections::BTreeMap, path::Path, sync::Arc, time::Instant};
use tokio::task::JoinSet;

const EXTRACT_SAMPLES: usize = 200;
/// Small on purpose: without a cache every sample is a real search.
const SEARCH_SAMPLES: usize = 20;

#[derive(Debug, Serialize)]
pub struct Measurement {
    pub value: Value,
    pub unit: &'static str,
    pub samples: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct BenchReport {
    pub schema_version: u32,
    /// `measured` only for a release build with a real engine; else `preview`,
    /// which the trailer refuses to print.
    pub status: &'static str,
    pub sonde_version: &'static str,
    pub os: &'static str,
    pub arch: &'static str,
    pub build: &'static str,
    pub measured_at: String,
    /// Set by `SONDE_COMMIT` at build time.
    pub commit: Option<&'static str>,
    pub command: String,
    pub machine: Machine,
    pub measurements: BTreeMap<&'static str, Measurement>,
}

#[derive(Debug, Serialize)]
pub struct Machine {
    pub cpu: Option<String>,
    pub cores: usize,
    pub memory_gb: Option<f64>,
    pub os: Option<String>,
    pub chromium: Option<String>,
}

/// The value after `key` in a `key <separator> value` file.
fn field(path: &str, key: &str) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let rest = text.lines().find_map(|l| l.strip_prefix(key))?;
    let value = rest.trim_start_matches([' ', '\t', ':', '=']);
    Some(value.trim().trim_matches('"').to_owned())
}

async fn machine(chromium: Option<&Path>) -> Machine {
    let version = async {
        let exe = sonde_browser::discover_chromium(chromium).ok()?;
        let mut command = tokio::process::Command::new(exe);
        let out = command.arg("--version").output().await.ok()?;
        Some(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    };
    let kib = field("/proc/meminfo", "MemTotal").and_then(|v| {
        let digits = v.split_whitespace().next()?;
        digits.parse::<f64>().ok()
    });
    Machine {
        cpu: field("/proc/cpuinfo", "model name"),
        cores: std::thread::available_parallelism().map_or(1, usize::from),
        memory_gb: kib.map(|kib| (kib * 1024.0 / 1e9).round()),
        os: field("/etc/os-release", "PRETTY_NAME"),
        chromium: version.await,
    }
}

/// Three significant digits, so a fast figure never rounds to zero.
pub(crate) fn round3(x: f64) -> f64 {
    if x <= 0.0 || !x.is_finite() {
        return 0.0;
    }
    let scale = 10f64.powi(2 - x.log10().floor() as i32);
    (x * scale).round() / scale
}

fn median(mut ms: Vec<f64>) -> Option<f64> {
    ms.sort_by(f64::total_cmp);
    let n = ms.len();
    (n > 0).then(|| f64::midpoint(ms[(n - 1) / 2], ms[n / 2]))
}

fn timing(result: SondeResult<Vec<f64>>) -> Measurement {
    let (value, samples, error) = match result {
        Ok(ms) => {
            let n = ms.len();
            (median(ms).map(round3), n, None)
        }
        Err(e) => (None, 0, Some(e.to_string())),
    };
    Measurement {
        value: json!(value),
        unit: "ms",
        samples,
        error,
    }
}

fn single(value: Option<Value>, unit: &'static str) -> Measurement {
    Measurement {
        samples: usize::from(value.is_some()),
        value: value.unwrap_or(Value::Null),
        unit,
        error: None,
    }
}

/// A deterministic article of roughly 40 KB.
fn fixture() -> String {
    let mut body = String::from(
        "<!doctype html><html><head><title>Bench</title></head><body><nav><a href=\"/\">Home</a></nav><main><h1>Bench article</h1>",
    );
    for i in 0..60 {
        body.push_str(&format!(
            "<section><h2>Section {i}</h2><p>Sonde reads <strong>pages</strong> into <em>Markdown</em>. \
             Follow <a href=\"/item/{i}\">item {i}</a> for the details of this paragraph, which is long \
             enough to resemble real prose and to give the converter something to wrap.</p>\
             <ul><li>first</li><li>second</li></ul><table><tr><th>k</th><th>v</th></tr><tr><td>{i}</td>\
             <td>value</td></tr></table><pre><code>let x = {i};</code></pre></section>"
        ));
    }
    body.push_str("</main><footer>Footer</footer></body></html>");
    body
}

async fn extract_timings(
    rt: &dyn SondeRuntime,
    formats: Vec<ExtractFormat>,
) -> SondeResult<Vec<f64>> {
    let url = Url::parse("https://example.com/bench")?;
    let request = ExtractRequest {
        url: url.clone(),
        final_url: url,
        body: fixture().into(),
        content_type: Some("text/html; charset=utf-8".into()),
        options: ExtractOptions {
            formats,
            ..ExtractOptions::default()
        },
    };
    let extractor = rt.extractor();
    tokio::task::spawn_blocking(move || {
        (0..EXTRACT_SAMPLES)
            .map(|_| {
                let start = Instant::now();
                extractor.extract(&request)?;
                Ok(start.elapsed().as_secs_f64() * 1000.0)
            })
            .collect()
    })
    .await
    .map_err(|e| SondeError::internal(format!("benchmark task failed: {e}")))?
}

/// The first query fills the cache and is not counted.
async fn search_timings(rt: &dyn SondeRuntime) -> SondeResult<Vec<f64>> {
    let request = SearchRequest::new("rust programming language");
    let search = rt.search();
    search.search(&request).await?;
    let mut ms = Vec::with_capacity(SEARCH_SAMPLES);
    for _ in 0..SEARCH_SAMPLES {
        let start = Instant::now();
        search.search(&request).await?;
        ms.push(start.elapsed().as_secs_f64() * 1000.0);
    }
    Ok(ms)
}

/// Open every session the pool allows at once, then count those that answer.
async fn sessions(rt: &dyn SondeRuntime, max: usize) -> Measurement {
    let pool = rt.browser();
    let mut tasks = JoinSet::new();
    for _ in 0..max {
        let pool = Arc::clone(&pool);
        tasks.spawn(async move {
            let session = pool
                .create(CreateSessionRequest {
                    timeout_secs: 120,
                    ..CreateSessionRequest::default()
                })
                .await?;
            let acted = pool
                .act(
                    &session.id,
                    PageActionRequest {
                        action: PageAction::Snapshot,
                        screenshot: false,
                    },
                )
                .await;
            Ok::<_, SondeError>((session.id, acted.err()))
        });
    }
    let (mut passed, mut error, mut open) = (0usize, None, Vec::new());
    while let Some(done) = tasks.join_next().await {
        match done {
            Ok(Ok((id, failed))) => {
                open.push(id);
                match failed {
                    None => passed += 1,
                    Some(e) => error = Some(e.to_string()),
                }
            }
            Ok(Err(e)) => error = Some(e.to_string()),
            Err(e) => error = Some(e.to_string()),
        }
    }
    for id in open {
        if let Err(e) = pool.close(&id).await {
            error = Some(e.to_string());
        }
    }
    Measurement {
        value: json!((passed > 0).then_some(passed)),
        unit: "count",
        samples: max,
        error,
    }
}

fn resident_mb() -> Option<f64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let kib: f64 = status
        .lines()
        .find_map(|l| l.strip_prefix("VmRSS:"))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()?;
    Some(round3(kib * 1024.0 / 1e6))
}

fn binary_mb() -> Option<f64> {
    let len = std::fs::metadata(std::env::current_exe().ok()?).ok()?.len();
    Some(round3(len as f64 / 1e6))
}

pub(crate) async fn run(rt: &dyn SondeRuntime, engine_is_real: bool) -> BenchReport {
    // Before any work, so it reflects an idle process.
    let idle = resident_mb();
    let mut m = BTreeMap::new();
    m.insert("idle_ram_mb", single(idle.map(|v| json!(v)), "MB"));
    m.insert("binary_mb", single(binary_mb().map(|v| json!(v)), "MB"));
    m.insert(
        "html_to_md_p50",
        timing(extract_timings(rt, vec![ExtractFormat::Markdown]).await),
    );
    let all = vec![
        ExtractFormat::Markdown,
        ExtractFormat::Text,
        ExtractFormat::Links,
        ExtractFormat::Metadata,
    ];
    m.insert("extract_ms_p50", timing(extract_timings(rt, all).await));
    m.insert("search_cache_ms_p50", timing(search_timings(rt).await));
    let max = rt.browser().stats().await.max;
    m.insert("sessions", sessions(rt, max).await);
    let release = !cfg!(debug_assertions);
    BenchReport {
        schema_version: 1,
        commit: option_env!("SONDE_COMMIT"),
        command: format!("SONDE_MAX_SESSIONS={max} sonde bench"),
        machine: machine(rt.config().chromium_path.as_deref()).await,
        status: if engine_is_real && release {
            "measured"
        } else {
            "preview"
        },
        sonde_version: env!("CARGO_PKG_VERSION"),
        os: std::env::consts::OS,
        arch: std::env::consts::ARCH,
        build: if release { "release" } else { "debug" },
        measured_at: Utc::now().to_rfc3339(),
        measurements: m,
    }
}

pub(crate) fn write(report: &BenchReport, path: &Path) -> SondeResult<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    let mut text = serde_json::to_string_pretty(report)?;
    text.push('\n');
    std::fs::write(path, text)?;
    Ok(())
}
