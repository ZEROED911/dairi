//! Readiness-indexed PSO scheduling. Each unresolved shader stage has one
//! producer and reverse edges to the pipelines it unblocks.

use super::{
    GRAPHICS_SCAN, HashMap, MAKING, Ordering, Pending, QUEUED, REQUESTED, Shader, TIER_DRAWN,
    TIER_NO_DEPTH_OTHER, TIER_NO_DEPTH_SHADOW, Work,
};
use std::collections::{HashSet, VecDeque};
use std::sync::Arc;

const LANES: usize = 6;

struct Pipeline {
    pending: Arc<Pending>,
    lane: usize,
    stages: Vec<usize>,
    uses: Vec<usize>,
    skipped: bool,
    bumped: bool,
}

struct Stage {
    shader: Arc<Shader>,
    quad: bool,
    lane: usize,
    running: bool,
    producer: Option<crate::deadline::Producer>,
    loan: Option<crate::deadline::Loan>,
    consumers: Vec<usize>,
    waiting_for: Option<usize>,
    variants: Vec<usize>,
}

struct StageUse {
    shader: Arc<Shader>,
    quad: bool,
    count: usize,
    active: usize,
    pressure_shed: bool,
}

#[derive(Default)]
pub(super) struct Graph {
    pipelines: HashMap<usize, Pipeline>,
    stages: HashMap<usize, Stage>,
    failed: HashSet<usize>,
    uses: HashMap<usize, StageUse>,
    active: HashMap<usize, Vec<usize>>,
    idle: HashMap<usize, (Arc<Shader>, bool)>,
    ready: [VecDeque<usize>; LANES],
    translate: [VecDeque<usize>; LANES],
}

fn lane(p: &Pending) -> usize {
    if p.queue_state.load(Ordering::Relaxed) == REQUESTED {
        0
    } else if p.computes() {
        1
    } else {
        match p.preload_tier() {
            TIER_DRAWN => 2,
            TIER_NO_DEPTH_SHADOW => 3,
            TIER_NO_DEPTH_OTHER => 4,
            _ => 5,
        }
    }
}

fn translated(shader: &Shader, quad: bool) -> bool {
    if quad {
        shader.quad.get().is_some()
    } else {
        shader.translated.get().is_some()
    }
}

fn queued(p: &Pending) -> bool {
    matches!(p.queue_state.load(Ordering::Relaxed), QUEUED | REQUESTED)
}

impl Graph {
    pub(super) fn add(&mut self, pending: Arc<Pending>) {
        if !queued(&pending) {
            return;
        }
        let id = Arc::as_ptr(&pending) as usize;
        let lane = lane(&pending);
        let mut node = if let Some(mut node) = self.pipelines.remove(&id) {
            if lane >= node.lane {
                self.pipelines.insert(id, node);
                return;
            }
            node.lane = lane;
            if node.skipped {
                // A foreground request can no longer pass over a warm blob.
                node.skipped = false;
                self.link(id, &mut node);
                self.register_use(&mut node);
            } else {
                for &key in &node.stages {
                    self.raise_stage(key, lane);
                }
            }
            node
        } else {
            let skipped = lane != 0 && pending.warm_candidate.load(Ordering::Relaxed);
            let mut node = Pipeline {
                pending,
                lane,
                stages: Vec::new(),
                uses: Vec::new(),
                skipped,
                bumped: false,
            };
            if !skipped {
                self.link(id, &mut node);
                self.register_use(&mut node);
            }
            node
        };
        node.bumped = false;
        if node.stages.is_empty() {
            self.ready[lane].push_back(id);
        }
        self.pipelines.insert(id, node);
    }

    fn register_use(&mut self, node: &mut Pipeline) {
        for (shader, key) in node.pending.shaders.iter().zip(node.pending.stage_keys()) {
            if !matches!(shader.stage, "compute" | "vertex" | "pixel" | "mesh")
                || node.uses.contains(&key)
            {
                continue;
            }
            node.uses.push(key);
            self.idle.remove(&key);
            let usage = self.uses.entry(key).or_insert_with(|| StageUse {
                shader: shader.clone(),
                quad: key & 1 != 0,
                count: 0,
                active: 0,
                pressure_shed: false,
            });
            usage.count += 1;
        }
    }

    fn activate(&mut self, id: usize, node: Pipeline) -> Arc<Pending> {
        for &key in &node.uses {
            self.uses.get_mut(&key).unwrap().active += 1;
        }
        self.active.insert(id, node.uses);
        node.pending
    }

    pub(super) fn claim(&mut self, pending: &Pending) {
        let id = std::ptr::from_ref(pending) as usize;
        if let Some(node) = self.pipelines.remove(&id) {
            self.activate(id, node);
        }
    }

    pub(super) fn take_active(&mut self, pending: &Pending) -> Vec<usize> {
        self.active
            .remove(&(std::ptr::from_ref(pending) as usize))
            .unwrap_or_default()
    }

    pub(super) fn release(&mut self, keys: Vec<usize>, active: bool) {
        for key in keys {
            let usage = self.uses.get_mut(&key).expect("live shader dependency");
            usage.count -= 1;
            if active {
                usage.active -= 1;
            }
            if usage.count == 0 {
                let usage = self.uses.remove(&key).unwrap();
                self.idle.insert(key, (usage.shader, usage.quad));
            }
        }
    }

    pub(super) fn take_idle(&mut self, limit: usize, pressure: bool) -> Vec<(Arc<Shader>, bool)> {
        let keys: Vec<_> = self.idle.keys().take(limit).copied().collect();
        let mut candidates: Vec<_> = keys
            .into_iter()
            .filter_map(|key| self.idle.remove(&key))
            .collect();
        if pressure && candidates.len() < limit {
            // Pending consumers have a persistent translation to reopen. Never
            // shed a stage currently being translated or needed by an active PSO.
            for (key, usage) in &mut self.uses {
                if usage.active == 0
                    && !usage.pressure_shed
                    && !self.stages.contains_key(key)
                    && translated(&usage.shader, usage.quad)
                {
                    usage.pressure_shed = true;
                    candidates.push((usage.shader.clone(), usage.quad));
                    if candidates.len() == limit {
                        break;
                    }
                }
            }
        }
        candidates
    }

    fn link(&mut self, id: usize, node: &mut Pipeline) {
        for (shader, key) in node.pending.shaders.iter().zip(node.pending.stage_keys()) {
            if !matches!(shader.stage, "compute" | "vertex" | "pixel" | "mesh") {
                continue;
            }
            let quad = key & 1 != 0;
            if translated(shader, quad) || self.failed.contains(&key) {
                continue;
            }
            let normal = key & !1;
            let base = (quad && !translated(shader, false) && !self.failed.contains(&normal))
                .then_some(normal);
            if let Some(normal) = base {
                self.link_stage(id, node.lane, &mut node.stages, shader, normal, None);
            }
            self.link_stage(id, node.lane, &mut node.stages, shader, key, base);
        }
    }

    fn link_stage(
        &mut self,
        id: usize,
        lane: usize,
        missing: &mut Vec<usize>,
        shader: &Arc<Shader>,
        key: usize,
        base: Option<usize>,
    ) {
        if missing.contains(&key) {
            return;
        }
        missing.push(key);
        if let Some(stage) = self.stages.get_mut(&key) {
            stage.consumers.push(id);
            self.raise_stage(key, lane);
            return;
        }
        self.stages.insert(
            key,
            Stage {
                shader: shader.clone(),
                quad: key & 1 != 0,
                lane,
                running: false,
                producer: None,
                loan: None,
                consumers: vec![id],
                waiting_for: base,
                variants: Vec::new(),
            },
        );
        if let Some(normal) = base {
            self.stages
                .get_mut(&normal)
                .expect("quad stage base")
                .variants
                .push(key);
        } else {
            self.translate[lane].push_back(key);
        }
    }
    fn raise_stage(&mut self, key: usize, lane: usize) {
        if let Some(stage) = self.stages.get_mut(&key)
            && lane < stage.lane
        {
            stage.lane = lane;
            if !stage.running && stage.waiting_for.is_none() {
                self.translate[lane].push_front(key);
            } else if lane == 0 && stage.loan.is_none() {
                stage.loan = stage.producer.as_ref().and_then(|p| p.waiting());
            }
        }
    }

    pub(super) fn bump(&mut self, pending: &Arc<Pending>) {
        let id = Arc::as_ptr(pending) as usize;
        let Some(node) = self.pipelines.get_mut(&id) else {
            return;
        };
        if node.lane != 0 || node.bumped {
            return;
        }
        node.bumped = true;
        if node.stages.is_empty() {
            self.ready[0].push_front(id);
        } else {
            for &key in &node.stages {
                if self
                    .stages
                    .get(&key)
                    .is_some_and(|stage| !stage.running && stage.waiting_for.is_none())
                {
                    self.translate[0].push_front(key);
                }
            }
        }
    }

    pub(super) fn complete(&mut self, key: usize, failed: bool) {
        if failed {
            self.failed.insert(key);
        }
        let Some(stage) = self.stages.remove(&key) else {
            return;
        };
        for variant in stage.variants {
            if let Some(waiting) = self.stages.get_mut(&variant) {
                waiting.waiting_for = None;
                self.translate[waiting.lane].push_back(variant);
            }
        }
        for id in stage.consumers {
            let Some(node) = self.pipelines.get_mut(&id) else {
                continue;
            };
            if !queued(&node.pending) {
                if let Some(node) = self.pipelines.remove(&id) {
                    self.release(node.uses, false);
                }
                continue;
            }
            if let Some(at) = node.stages.iter().position(|&k| k == key) {
                node.stages.swap_remove(at);
                if node.stages.is_empty() {
                    self.ready[node.lane].push_back(id);
                }
            }
        }
    }

    fn ready(&mut self, lane: usize, compiling: &[(usize, usize)]) -> Option<Arc<Pending>> {
        loop {
            let at = self.ready[lane]
                .iter()
                .take(GRAPHICS_SCAN)
                .position(|id| {
                    self.pipelines.get(id).is_some_and(|node| {
                        node.lane == lane
                            && node.stages.is_empty()
                            && queued(&node.pending)
                            && !node
                                .pending
                                .stage_keys()
                                .any(|key| compiling.iter().any(|&(_, k)| k == key))
                    })
                })
                .unwrap_or(0);
            let id = self.ready[lane].remove(at)?;
            let Some(node) = self.pipelines.get(&id) else {
                continue;
            };
            if !queued(&node.pending) {
                if let Some(node) = self.pipelines.remove(&id) {
                    self.release(node.uses, false);
                }
                continue;
            }
            if node.lane != lane || !node.stages.is_empty() {
                continue;
            }
            let node = self.pipelines.remove(&id).unwrap();
            return Some(self.activate(id, node));
        }
    }

    pub(super) fn pop(&mut self, bulk: bool, compiling: &[(usize, usize)]) -> Option<Work> {
        let count = if bulk { LANES } else { 1 };
        for lane in 0..count {
            loop {
                if let Some(pending) = self.ready(lane, compiling) {
                    // Called under the existing queue lock, as all claims are.
                    pending.queue_state.store(MAKING, Ordering::Relaxed);
                    return Some(Work::Pipeline(pending));
                }
                let Some(key) = self.translate[lane].pop_front() else {
                    break;
                };
                let Some(stage) = self.stages.get_mut(&key) else {
                    continue;
                };
                if stage.running || stage.lane != lane || stage.waiting_for.is_some() {
                    continue;
                }
                if translated(&stage.shader, stage.quad) {
                    self.complete(key, false);
                    continue;
                }
                stage.running = true;
                stage.producer = crate::deadline::Producer::registered();
                return Some(Work::Shader {
                    shader: stage.shader.clone(),
                    key,
                    quad: stage.quad,
                    urgent: lane == 0,
                });
            }
        }
        None
    }
}
