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
}

#[derive(Default)]
pub(super) struct Graph {
    pipelines: HashMap<usize, Pipeline>,
    stages: HashMap<usize, Stage>,
    failed: HashSet<usize>,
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
                skipped,
                bumped: false,
            };
            if !skipped {
                self.link(id, &mut node);
            }
            node
        };
        node.bumped = false;
        if node.stages.is_empty() {
            self.ready[lane].push_back(id);
        }
        self.pipelines.insert(id, node);
    }

    fn link(&mut self, id: usize, node: &mut Pipeline) {
        for (shader, key) in node.pending.shaders.iter().zip(node.pending.stage_keys()) {
            let quad = key & 1 != 0;
            if !matches!(shader.stage, "compute" | "vertex" | "pixel" | "mesh")
                || translated(shader, quad)
                || self.failed.contains(&key)
                || node.stages.contains(&key)
            {
                continue;
            }
            node.stages.push(key);
            if let Some(stage) = self.stages.get_mut(&key) {
                stage.consumers.push(id);
                self.raise_stage(key, node.lane);
            } else {
                self.stages.insert(
                    key,
                    Stage {
                        shader: shader.clone(),
                        quad,
                        lane: node.lane,
                        running: false,
                        producer: None,
                        loan: None,
                        consumers: vec![id],
                    },
                );
                self.translate[node.lane].push_back(key);
            }
        }
    }

    fn raise_stage(&mut self, key: usize, lane: usize) {
        if let Some(stage) = self.stages.get_mut(&key)
            && lane < stage.lane
        {
            stage.lane = lane;
            if !stage.running {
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
                if self.stages.get(&key).is_some_and(|stage| !stage.running) {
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
        for id in stage.consumers {
            let Some(node) = self.pipelines.get_mut(&id) else {
                continue;
            };
            if !queued(&node.pending) {
                self.pipelines.remove(&id);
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
                self.pipelines.remove(&id);
                continue;
            }
            if node.lane != lane || !node.stages.is_empty() {
                continue;
            }
            return self.pipelines.remove(&id).map(|node| node.pending);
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
                if stage.running || stage.lane != lane {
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
