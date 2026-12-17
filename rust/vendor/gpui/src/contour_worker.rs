//! Exact immutable geometry preparation on one owned, bounded CPU worker.
//! No native window, App, input handler or controller crosses this boundary.
use super::{ClipChain, MaskCache, RasterMask, raster_cancellable};
use anyhow::{Result, ensure};
use futures::channel::oneshot;
use parking_lot::{Condvar, Mutex};
use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

const MAX_JOBS: usize = 8;
const MAX_JOB_GEOMETRY_BYTES: usize = 2 * 1024 * 1024;
struct Job {
    chain: Arc<ClipChain>,
    epoch: AtomicU64,
    canceled: AtomicBool,
    bytes: usize,
}
#[derive(Default)]
struct State {
    cache: MaskCache,
    failures: VecDeque<(Arc<ClipChain>, String)>,
    queue: VecDeque<Arc<Job>>,
    pending: Vec<Arc<Job>>,
    active: Option<Arc<Job>>,
    geometry_bytes: usize,
    epoch: u64,
    version: u64,
    shutdown: bool,
    waiters: Vec<oneshot::Sender<()>>,
    #[cfg(test)]
    gate: Option<Arc<std::sync::Barrier>>,
}
/// One worker belongs to a Window and is shared by its two scene buffers.
/// Drop cancels outstanding work and wakes waiters without joining on the UI
/// thread. The owned thread then exits; no callback can touch a dead window.
pub(crate) struct MaskWorker {
    state: Arc<(Mutex<State>, Condvar)>,
}
impl MaskWorker {
    #[cfg(test)]
    pub(crate) fn hold_work_for_test(&self, gate: Arc<std::sync::Barrier>) {
        let mut state = self.state.0.lock();
        assert!(state.pending.is_empty());
        state.gate = Some(gate);
    }
    #[cfg(test)]
    pub(crate) fn has_pending_for_test(&self) -> bool {
        !self.state.0.lock().pending.is_empty()
    }
    pub(crate) fn new() -> Result<Arc<Self>> {
        let state = Arc::new((Mutex::new(State::default()), Condvar::new()));
        let owned = state.clone();
        std::thread::Builder::new()
            .name("ouros-contour".into())
            .spawn(move || run(owned))?;
        Ok(Arc::new(Self { state }))
    }
    pub(crate) fn peek(&self, chain: &Arc<ClipChain>) -> Result<Option<RasterMask>> {
        let state = self.state.0.lock();
        ensure!(!state.shutdown, "contour worker stopped");
        if let Some((_, error)) = state
            .failures
            .iter()
            .find(|(known, _)| known.as_ref() == chain.as_ref())
        {
            anyhow::bail!("background contour preparation failed: {error}");
        }
        Ok(state
            .cache
            .entries
            .iter()
            .find(|(known, _)| known.as_ref() == chain.as_ref())
            .map(|(_, mask)| mask.clone()))
    }
    pub(crate) fn begin_frame(&self) -> u64 {
        let mut state = self.state.0.lock();
        state.epoch = state.epoch.checked_add(1).expect("contour epoch exhausted");
        state.epoch
    }
    pub(crate) fn lookup(
        &self,
        chain: &Arc<ClipChain>,
        epoch: u64,
    ) -> Result<Option<(RasterMask, bool)>> {
        let mut state = self.state.0.lock();
        ensure!(!state.shutdown, "contour worker stopped");
        if state
            .cache
            .entries
            .iter()
            .any(|(known, _)| known.as_ref() == chain.as_ref())
        {
            // The lock and exact-key lookup guarantee that get cannot rasterize.
            return state.cache.get(chain).map(Some);
        }
        if let Some((_, error)) = state
            .failures
            .iter()
            .find(|(known, _)| known.as_ref() == chain.as_ref())
        {
            anyhow::bail!("background contour preparation failed: {error}");
        }
        if let Some(job) = state.pending.iter().find(|job| {
            !job.canceled.load(Ordering::Acquire) && job.chain.as_ref() == chain.as_ref()
        }) {
            job.epoch.store(epoch, Ordering::Release);
            return Ok(None);
        }
        let bytes = chain.retained_geometry_bytes();
        ensure!(
            bytes <= MAX_JOB_GEOMETRY_BYTES,
            "contour worker geometry budget exceeded"
        );
        if state.pending.len() >= MAX_JOBS || state.geometry_bytes + bytes > MAX_JOB_GEOMETRY_BYTES
        {
            // Queue pressure is observable as preparation pending; no CPU work
            // falls back onto the paint thread and no stale mask is returned.
            return Ok(None);
        }
        let job = Arc::new(Job {
            chain: chain.clone(),
            epoch: AtomicU64::new(epoch),
            canceled: AtomicBool::new(false),
            bytes,
        });
        state.geometry_bytes += bytes;
        state.pending.push(job.clone());
        state.queue.push_back(job);
        self.state.1.notify_one();
        Ok(None)
    }
    pub(crate) fn finish_frame(&self, epoch: u64) -> u64 {
        let mut state = self.state.0.lock();
        for job in &state.pending {
            if job.epoch.load(Ordering::Acquire) != epoch {
                job.canceled.store(true, Ordering::Release);
            }
        }
        state
            .queue
            .retain(|job| !job.canceled.load(Ordering::Acquire));
        let active = state.active.clone();
        state.pending.retain(|job| {
            !job.canceled.load(Ordering::Acquire)
                || active
                    .as_ref()
                    .is_some_and(|active| Arc::ptr_eq(active, job))
        });
        state.geometry_bytes = state.pending.iter().map(|job| job.bytes).sum();
        state.version
    }
    /// The worker published a mask after `version` was sampled.
    pub(crate) fn advanced(&self, version: u64) -> bool {
        self.state.0.lock().version != version
    }

    pub(crate) fn changed(&self, version: u64) -> Result<Option<oneshot::Receiver<()>>> {
        let mut state = self.state.0.lock();
        state.waiters.retain(|sender| !sender.is_canceled());
        if state.version != version || state.pending.is_empty() || state.shutdown {
            return Ok(None);
        }
        ensure!(
            state.waiters.len() < 8,
            "contour completion waiter budget exceeded"
        );
        let (sender, receiver) = oneshot::channel();
        state.waiters.push(sender);
        Ok(Some(receiver))
    }
}
impl Drop for MaskWorker {
    fn drop(&mut self) {
        let mut state = self.state.0.lock();
        state.shutdown = true;
        for job in &state.pending {
            job.canceled.store(true, Ordering::Release);
        }
        state.queue.clear();
        state.waiters.clear();
        self.state.1.notify_one();
    }
}
fn run(shared: Arc<(Mutex<State>, Condvar)>) {
    loop {
        let job = {
            let mut state = shared.0.lock();
            while state.queue.is_empty() && !state.shutdown {
                shared.1.wait(&mut state);
            }
            if state.shutdown {
                return;
            }
            let job = state
                .queue
                .pop_front()
                .expect("nonempty contour work queue");
            state.active = Some(job.clone());
            job
        };
        #[cfg(test)]
        {
            let gate = { shared.0.lock().gate.clone() };
            if let Some(gate) = gate {
                gate.wait();
            }
        }
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            raster_cancellable(&job.chain, Some(&job.canceled))
        }))
        .unwrap_or_else(|_| Err(anyhow::anyhow!("contour worker panicked")));
        let waiters = {
            let mut state = shared.0.lock();
            if !job.canceled.load(Ordering::Acquire) && !state.shutdown {
                match result {
                    Ok(mask) => {
                        if let Err(error) = state.cache.store(job.chain.clone(), mask) {
                            state
                                .failures
                                .push_back((job.chain.clone(), error.to_string()));
                        }
                    }
                    Err(error) => state
                        .failures
                        .push_back((job.chain.clone(), error.to_string())),
                }
                while state.failures.len() > 16 {
                    state.failures.pop_front();
                }
            }
            state.pending.retain(|pending| !Arc::ptr_eq(pending, &job));
            state.geometry_bytes = state.pending.iter().map(|job| job.bytes).sum();
            state.active = None;
            state.version = state
                .version
                .checked_add(1)
                .expect("contour completion version exhausted");
            std::mem::take(&mut state.waiters)
        };
        for waiter in waiters {
            let _ = waiter.send(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Bounds, PaintContour, ScaledPixels, point, px, size};
    fn shape(x: f32) -> Arc<ClipChain> {
        let contour = PaintContour::from_polygon(vec![
            point(px(x), px(0.)),
            point(px(x + 20.), px(0.)),
            point(px(x + 20.), px(30.)),
            point(px(x), px(30.)),
        ])
        .unwrap();
        let scope = super::super::ContourScope::default();
        let _guard = scope
            .push(
                &contour,
                1.,
                Bounds::new(
                    point(ScaledPixels(0.), ScaledPixels(0.)),
                    size(ScaledPixels(200.), ScaledPixels(200.)),
                ),
            )
            .unwrap();
        scope.custody().unwrap()
    }
    fn wait_until(mut predicate: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !predicate() {
            assert!(std::time::Instant::now() < deadline, "owned worker timeout");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }
    #[test]
    fn pending_work_never_rasterizes_on_caller_and_duplicate_keys_share_one_job() {
        let worker = MaskWorker::new().unwrap();
        let gate = Arc::new(std::sync::Barrier::new(2));
        worker.state.0.lock().gate = Some(gate.clone());
        let epoch = worker.begin_frame();
        let chain = shape(0.);
        assert!(worker.lookup(&chain, epoch).unwrap().is_none());
        assert!(worker.lookup(&chain, epoch).unwrap().is_none());
        let version = worker.finish_frame(epoch);
        assert_eq!(worker.state.0.lock().pending.len(), 1);
        assert!(worker.state.0.lock().cache.entries.is_empty());
        let mut wake = worker.changed(version).unwrap().unwrap();
        assert!(wake.try_recv().unwrap().is_none());
        gate.wait();
        wait_until(|| worker.state.0.lock().pending.is_empty());
        assert!(wake.try_recv().unwrap().is_some());
        let (mask, hit) = worker.lookup(&chain, epoch).unwrap().unwrap();
        assert!(hit);
        assert_eq!((mask.width, mask.height), (20, 30));
        assert!(mask.alpha.iter().all(|&alpha| alpha == 255));
    }
    #[test]
    fn superseded_jobs_cancel_without_becoming_failures_and_queue_is_bounded() {
        let worker = MaskWorker::new().unwrap();
        let gate = Arc::new(std::sync::Barrier::new(2));
        worker.state.0.lock().gate = Some(gate.clone());
        let first = worker.begin_frame();
        for index in 0..20 {
            assert!(
                worker
                    .lookup(&shape(index as f32), first)
                    .unwrap()
                    .is_none()
            );
        }
        {
            let state = worker.state.0.lock();
            assert_eq!(state.pending.len(), MAX_JOBS);
            assert!(state.geometry_bytes <= MAX_JOB_GEOMETRY_BYTES);
        }
        let second = worker.begin_frame();
        worker.finish_frame(second);
        {
            let state = worker.state.0.lock();
            assert!(state.queue.is_empty());
            assert!(state.pending.len() <= 1);
        }
        // A worker that has not yet claimed a job sees the empty queue and
        // does not enter the gate. A claimed job is canceled cooperatively.
        let active = worker.state.0.lock().active.is_some();
        if active {
            gate.wait();
        }
        wait_until(|| worker.state.0.lock().pending.is_empty());
        assert!(worker.state.0.lock().cache.entries.is_empty());
        assert!(worker.state.0.lock().failures.is_empty());
    }
}
