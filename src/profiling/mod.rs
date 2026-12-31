mod inspector;
mod tree;

use std::collections::HashMap;
use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::Arc;

use jemalloc_pprof::PROF_CTL;
use pprof::{ProfilerGuard, ProfilerGuardBuilder};
use serde_json::{Value, json};
use tikv_jemalloc_ctl::{epoch, stats};
use tokio::sync::Mutex;

use self::inspector::Inspector;
use self::tree::{Frame, Tree};
use crate::js;
use crate::logger::iso_time;

const SAMPLES_EACH_SECOND: i32 = 200;
const LONGEST_NAME: usize = 80;
const PLUMBING: [&str; 7] = ["alloc::", "<alloc::", "core::", "<core::", "std::", "<std::", "hashbrown::"];
const ALLOCATOR: [&str; 3] = ["__rust_alloc", "__rust_realloc", "_rjem_"];

struct Running<T> {
    started_at: i64,
    name: String,
    data: T,
}

#[derive(Default)]
struct Active {
    cpu: Option<Running<ProfilerGuard<'static>>>,
    heap: Option<Running<HashMap<Vec<usize>, f64>>>,
    inspector: Option<Inspector>,
}

#[derive(Default)]
pub struct Profiling(Mutex<Active>);

fn text(reason: impl std::fmt::Display) -> String {
    reason.to_string()
}

fn safe_name(payload: &Value) -> String {
    let name = js::at(payload, "name").as_str().unwrap_or_default().trim();
    let mut safe = String::new();
    for letter in name.chars() {
        if letter.is_ascii_alphanumeric() || matches!(letter, '.' | '_' | '-') {
            safe.push(letter);
        } else if !safe.ends_with('-') {
            safe.push('-');
        }
    }
    safe.trim_matches('-').chars().take(LONGEST_NAME).collect()
}

pub fn folder() -> String {
    std::env::var("RUSTLINK_PROFILER_DIR").unwrap_or_else(|_| String::from(".profiles"))
}

async fn save(kind: &str, extension: &str, name: &str, data: &Value) -> Result<String, String> {
    let folder = PathBuf::from(folder());
    tokio::fs::create_dir_all(&folder).await.map_err(text)?;
    let stamp = iso_time(js::now_ms()).replace([':', '.'], "-").replace('T', "_").replace('Z', "");
    let label = if name.is_empty() { String::new() } else { format!("-{name}") };
    let path = folder.join(format!("master-{}-{kind}-{stamp}{label}.{extension}", std::process::id()));
    tokio::fs::write(&path, data.to_string()).await.map_err(text)?;
    Ok(path.to_string_lossy().into_owned())
}

fn frames_at(address: usize) -> Vec<Frame> {
    let mut frames = Vec::new();
    backtrace::resolve(address.saturating_sub(1) as *mut c_void, |symbol| {
        frames.push(Frame {
            name: symbol.name().map(|name| format!("{name:#}")).unwrap_or_default(),
            url: symbol.filename().map(|path| path.to_string_lossy().into_owned()).unwrap_or_default(),
            line: symbol.lineno().unwrap_or_default(),
        });
    });
    frames.reverse();
    frames
}

async fn live_heap() -> Result<HashMap<Vec<usize>, f64>, String> {
    let control = PROF_CTL.as_ref().ok_or("The memory allocator was built without profiling")?;
    let profile = control.lock().await.dump_profile().map_err(text)?;
    let mut stacks = HashMap::new();
    for (stack, _) in profile.stacks {
        *stacks.entry(stack.addrs).or_default() += stack.weight;
    }
    Ok(stacks)
}

fn drop_plumbing(stack: &mut Vec<Frame>) {
    while stack.len() > 1
        && let Some(last) = stack.last()
        && PLUMBING.iter().any(|name| last.name.starts_with(name))
    {
        stack.pop();
    }
}

fn heap_tree(stacks: HashMap<Vec<usize>, f64>) -> Tree {
    let mut known: HashMap<usize, Vec<Frame>> = HashMap::new();
    let mut tree = Tree::new();
    for (addresses, bytes) in stacks {
        let mut stack: Vec<Frame> = Vec::new();
        for address in addresses {
            stack.extend(known.entry(address).or_insert_with(|| frames_at(address)).iter().cloned());
        }
        let allocator = stack.iter().position(|frame| ALLOCATOR.iter().any(|name| frame.name.contains(name)));
        stack.truncate(allocator.unwrap_or(stack.len()));
        drop_plumbing(&mut stack);
        tree.add(stack, bytes as u64);
    }
    tree
}

fn cpu_tree(guard: &ProfilerGuard<'_>) -> Result<Tree, String> {
    let report = guard.report().build().map_err(text)?;
    let mut tree = Tree::new();
    for (sample, count) in report.data {
        let thread = Frame { name: format!("({})", sample.thread_name_or_id()), ..Frame::default() };
        let frames = sample.frames.iter().rev().flat_map(|inlined| inlined.iter().rev()).map(|symbol| Frame {
            name: symbol.name(),
            url: symbol.filename.as_ref().map(|path| path.to_string_lossy().into_owned()).unwrap_or_default(),
            line: symbol.lineno.unwrap_or_default(),
        });
        tree.add(std::iter::once(thread).chain(frames), u64::try_from(count).unwrap_or_default());
    }
    Ok(tree)
}

pub struct Heap {
    pub used: usize,
    pub active: usize,
    pub resident: usize,
    pub mapped: usize,
    pub metadata: usize,
}

pub fn heap() -> Option<Heap> {
    epoch::advance().ok()?;
    Some(Heap {
        used: stats::allocated::read().ok()?,
        active: stats::active::read().ok()?,
        resident: stats::resident::read().ok()?,
        mapped: stats::mapped::read().ok()?,
        metadata: stats::metadata::read().ok()?,
    })
}

pub fn heap_spaces() -> Value {
    let Some(heap) = heap() else { return json!([]) };
    let space = |name: &str, size: usize, used: usize, physical: usize| {
        json!({
            "spaceName": name,
            "spaceSize": size,
            "spaceUsedSize": used,
            "spaceAvailableSize": size.saturating_sub(used),
            "physicalSpaceSize": physical
        })
    };
    json!([
        space("allocations", heap.active, heap.used, heap.active),
        space("allocator_metadata", heap.metadata, heap.metadata, heap.metadata),
        space("mapped", heap.mapped, heap.active, heap.resident)
    ])
}

impl Profiling {
    pub async fn status(&self) -> Value {
        let active = self.0.lock().await;
        json!({
            "inspectorUrl": active.inspector.as_ref().map(|inspector| &inspector.url),
            "cpuProfiling": active.cpu.is_some(),
            "cpuStartedAt": active.cpu.as_ref().map(|cpu| cpu.started_at),
            "heapSamplingActive": active.heap.is_some(),
            "heapSamplingStartedAt": active.heap.as_ref().map(|heap| heap.started_at)
        })
    }

    async fn start_cpu(&self, name: String) -> Result<(i64, bool), String> {
        let mut active = self.0.lock().await;
        if let Some(cpu) = &active.cpu {
            return Ok((cpu.started_at, true));
        }
        let guard = ProfilerGuardBuilder::default().frequency(SAMPLES_EACH_SECOND).build().map_err(text)?;
        let started_at = js::now_ms();
        active.cpu = Some(Running { started_at, name, data: guard });
        Ok((started_at, false))
    }

    async fn stop_cpu(&self) -> Result<(Running<()>, Value), String> {
        let cpu = self.0.lock().await.cpu.take().ok_or("CPU profiler is not active")?;
        let started_at = cpu.started_at;
        let ended_at = js::now_ms();
        let guard = cpu.data;
        let profile =
            tokio::task::spawn_blocking(move || cpu_tree(&guard).map(|tree| tree.cpu_profile(started_at, ended_at)));
        let profile = profile.await.map_err(text)??;
        Ok((Running { started_at, name: cpu.name, data: () }, profile))
    }

    async fn start_heap(&self, name: String) -> Result<(i64, bool), String> {
        let mut active = self.0.lock().await;
        if let Some(heap) = &active.heap {
            return Ok((heap.started_at, true));
        }
        let data = live_heap().await?;
        let started_at = js::now_ms();
        active.heap = Some(Running { started_at, name, data });
        Ok((started_at, false))
    }

    async fn stop_heap(&self) -> Result<(Running<()>, Tree), String> {
        let heap = self.0.lock().await.heap.take().ok_or("Heap sampling is not active")?;
        let mut stacks = live_heap().await?;
        for (stack, bytes) in heap.data {
            stacks.entry(stack).and_modify(|now| *now -= bytes);
        }
        stacks.retain(|_, bytes| *bytes >= 1.0);
        let tree = tokio::task::spawn_blocking(|| heap_tree(stacks)).await.map_err(text)?;
        Ok((Running { started_at: heap.started_at, name: heap.name, data: () }, tree))
    }

    async fn sampling_interval() -> Option<u64> {
        Some(1 << PROF_CTL.as_ref()?.lock().await.lg_sample())
    }

    async fn snapshot() -> Result<Value, String> {
        let stacks = live_heap().await?;
        tokio::task::spawn_blocking(|| heap_tree(stacks).heap_snapshot()).await.map_err(text)
    }

    async fn act(self: &Arc<Self>, action: &str, payload: &Value) -> Result<Value, String> {
        let pid = std::process::id();
        let named = |own: String| if own.is_empty() { safe_name(payload) } else { own };
        let begun = |(started_at, already): (i64, bool)| {
            if already {
                json!({"success": true, "alreadyActive": true, "pid": pid, "startedAt": started_at})
            } else {
                json!({"success": true, "pid": pid, "startedAt": started_at})
            }
        };
        match action {
            "openInspector" => {
                let host = js::at(payload, "host").as_str().unwrap_or("127.0.0.1");
                let port = js::at(payload, "port").as_u64().and_then(|port| u16::try_from(port).ok());
                let mut active = self.0.lock().await;
                active.inspector = None;
                let inspector = Inspector::open(Arc::clone(self), host, port.unwrap_or_default()).await?;
                let url = inspector.url.clone();
                active.inspector = Some(inspector);
                Ok(json!({"success": true, "pid": pid, "inspectorUrl": url}))
            }
            "closeInspector" => {
                self.0.lock().await.inspector = None;
                Ok(json!({"success": true, "pid": pid, "inspectorUrl": null}))
            }
            "cpuStart" => self.start_cpu(safe_name(payload)).await.map(begun),
            "cpuStop" => {
                let (cpu, profile) = self.stop_cpu().await?;
                let path = save("cpu", "cpuprofile", &named(cpu.name), &profile).await?;
                Ok(json!({
                    "success": true,
                    "pid": pid,
                    "startedAt": cpu.started_at,
                    "endedAt": js::now_ms(),
                    "outputPath": path
                }))
            }
            "heapSnapshot" => {
                let path = save("heap", "heapsnapshot", &safe_name(payload), &Self::snapshot().await?).await?;
                Ok(json!({"success": true, "pid": pid, "outputPath": path}))
            }
            "heapSamplingStart" => {
                let mut started = begun(self.start_heap(safe_name(payload)).await?);
                if started.get("alreadyActive").is_none() {
                    started["samplingInterval"] = json!(Self::sampling_interval().await);
                }
                Ok(started)
            }
            "heapSamplingStop" => {
                let (heap, tree) = self.stop_heap().await?;
                let data = json!({"profile": tree.sampling_profile()});
                let path = save("heap-sampling", "heapsampling.json", &named(heap.name), &data).await?;
                Ok(json!({
                    "success": true,
                    "pid": pid,
                    "startedAt": heap.started_at,
                    "endedAt": js::now_ms(),
                    "outputPath": path,
                    "topSites": tree.top_sites()
                }))
            }
            "forceGc" => Err(String::from("GC not exposed. Start Rustlink with --expose-gc to enable forceGc.")),
            _ => Err(format!("Unsupported profiler action: {action}")),
        }
    }

    pub async fn run(self: &Arc<Self>, action: &str, payload: &Value) -> Value {
        self.act(action, payload).await.unwrap_or_else(|reason| json!({"success": false, "error": reason}))
    }
}
