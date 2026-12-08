use ash::vk;
use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{
    AtomicBool,
    Ordering::{Acquire, Release},
};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use crate::{device::lock, gpu_time::host_nanos, Device};

// A query in a multiview subpass may use up to 32 consecutive indices.
const STRIDE: u32 = 32;
const MAX: u32 = 32_768;
static ACTIVE: AtomicBool = AtomicBool::new(false);
static TRACE: OnceLock<Mutex<Option<Trace>>> = OnceLock::new();
thread_local! { static DRAW: std::cell::Cell<&'static str> = const { std::cell::Cell::new("other") }; }

struct Trace {
    raw: ash::Device,
    pool: vk::QueryPool,
    buffers: HashMap<vk::CommandBuffer, Vec<usize>>,
    rows: Vec<(&'static str, u64, u64)>,
    missed: [u64; 2],
}

fn log(args: std::fmt::Arguments<'_>) {
    let pid = std::process::id();
    let _ = writeln!(std::io::stderr().lock(), "m2v-fragments {pid} {args}");
}

pub(crate) fn start(device: Device, gate: PathBuf) {
    if let Err(error) = std::thread::Builder::new().spawn(move || capture(&device, gate)) {
        log(format_args!("error thread {error}"));
    }
}

fn capture(device: &Device, gate: PathBuf) {
    let tick = Duration::from_millis(25);
    while !gate.exists() {
        std::thread::sleep(tick);
    }
    let Some(_busy) = crate::exit_guard::enter() else {
        return;
    };
    let state = Mutex::new(None);
    if TRACE.set(state).is_err() {
        log(format_args!("error multiple devices"));
        return;
    }
    let state = TRACE.get().unwrap();
    let raw: ash::Device = (**device.shared().vk()).clone();
    let info = vk::QueryPoolCreateInfo::default()
        .query_type(vk::QueryType::PIPELINE_STATISTICS)
        .pipeline_statistics(vk::QueryPipelineStatisticFlags::FRAGMENT_SHADER_INVOCATIONS)
        .query_count(MAX * STRIDE);
    // SAFETY: the owned device enabled pipeline statistics and host query reset.
    let Ok(pool) = (unsafe { raw.create_query_pool(&info, None) }) else {
        log(format_args!("error create pool"));
        return;
    };
    unsafe { raw.reset_query_pool(pool, 0, MAX * STRIDE) };
    *lock(state) = Some(Trace {
        raw,
        pool,
        buffers: HashMap::new(),
        rows: Vec::new(),
        missed: [0; 2],
    });
    ACTIVE.store(true, Release);
    drop(_busy);
    log(format_args!("ready {}", host_nanos()));

    while gate.exists() {
        std::thread::sleep(tick);
    }
    ACTIVE.store(false, Release);
    // Do not read queries during the capture: lavapipe waits the device idle even without WAIT.
    let trace = loop {
        if let Some(trace) = lock(state).take_if(|t| !t.rows.iter().any(|row| row.2 == 0)) {
            break trace;
        }
        std::thread::sleep(tick);
    };
    let Some(_busy) = crate::exit_guard::enter() else {
        return;
    };
    let mut values = vec![[0u64; 2]; trace.rows.len() * STRIDE as usize];
    let result = if values.is_empty() {
        Ok(())
    } else {
        // SAFETY: the tracked command buffers retired; no more commands can use this pool.
        unsafe {
            trace.raw.get_query_pool_results(
                trace.pool,
                0,
                &mut values,
                vk::QueryResultFlags::TYPE_64 | vk::QueryResultFlags::WITH_AVAILABILITY,
            )
        }
    };
    unsafe { trace.raw.destroy_query_pool(trace.pool, None) };
    if matches!(result, Ok(()) | Err(vk::Result::NOT_READY)) {
        for ((route, began, ended), group) in trace
            .rows
            .into_iter()
            .zip(values.chunks_exact(STRIDE as usize))
        {
            // Lavapipe gives multiview's result to the first slot.
            let [count, ready] = group[0];
            if ready != 0 {
                log(format_args!("row {began} {ended} {route} {count}"));
            }
        }
        log(format_args!("done {} {}", trace.missed[0], trace.missed[1]));
    } else {
        log(format_args!("error results {result:?}"));
    }
}

pub(crate) fn attach(device: impl FnOnce() -> vk::Device, cb: vk::CommandBuffer) {
    if armed() {
        if let Some(t) = lock(TRACE.get().unwrap()).as_mut() {
            if t.raw.handle() == device() {
                t.buffers.entry(cb).or_default();
            }
        }
    }
}

pub(crate) fn retire(cb: vk::CommandBuffer, submitted: u64) {
    let mut trace = lock(TRACE.get().unwrap());
    if let Some(t) = trace.as_mut() {
        if let Some(indices) = t.buffers.remove(&cb) {
            let end = host_nanos();
            for i in indices {
                let (_, start, stop) = &mut t.rows[i];
                *start = (*start).max(submitted);
                *stop = end;
            }
        }
    }
}

pub(crate) fn draw<T>(route: &'static str, record: impl FnOnce() -> T) -> T {
    if !ACTIVE.load(Acquire) {
        return record();
    }
    let prior = DRAW.replace(route);
    let value = record();
    DRAW.set(prior);
    value
}

pub(crate) fn tracking() -> bool {
    TRACE.get().is_some()
}

pub(crate) fn armed() -> bool {
    ACTIVE.load(Acquire)
}

pub(crate) struct Query(vk::PFN_vkCmdEndQuery, vk::CommandBuffer, vk::QueryPool, u32);
impl Drop for Query {
    fn drop(&mut self) {
        // SAFETY: the scope ends in the same recording as the begin, immediately after its command.
        unsafe { (self.0)(self.1, self.2, self.3) };
    }
}

pub(super) fn begin(cb: vk::CommandBuffer, route: Option<&'static str>) -> Option<Query> {
    let mut trace = lock(TRACE.get()?);
    let t = trace.as_mut()?;
    if !armed() {
        return None;
    }
    let route = route.unwrap_or_else(|| DRAW.get());
    let Some(indices) = t.buffers.get_mut(&cb) else {
        t.missed[0] += 1;
        return None;
    };
    let i = t.rows.len();
    if i >= MAX as usize {
        t.missed[1] += 1;
        return None;
    }
    t.rows.push((route, host_nanos(), 0));
    indices.push(i);
    let at = i as u32 * STRIDE;
    // SAFETY: only the caller records cb; this index is fresh and the pool outlives its execution.
    unsafe {
        t.raw
            .cmd_begin_query(cb, t.pool, at, vk::QueryControlFlags::empty())
    };
    Some(Query(t.raw.fp_v1_0().cmd_end_query, cb, t.pool, at))
}
