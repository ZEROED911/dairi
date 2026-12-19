import {test} from 'node:test'
import assert from 'node:assert/strict'
import {analyze, report, diff} from './dairi-loganalyze.mjs'

test('same build restarts, snapshots and missing readings',async()=>{
  const [a,b]=await analyze(['ignored','DAIRI-BUILD-ID:abc;','SESSION SO FAR: fps_avg=24',
    'DAIRI-BUILD-ID:abc;','SESSION SO FAR: fps_avg=19','SESSION SUMMARY: fps_avg=41 secs=60 severe_hitches=1',
    'prep parts: parts=heap=1.25/3 heap_early=0.5/4','hitch: frame interval exceeded threshold dt_ms=321.5',
    'hitch: who held it: cause=Paging dt_ms=321.5 private-name','memory: private_mb=18000 avail_commit_mb=9000',
    'aim window max_us=52000','card profile: barrier_calls_per_frame="12" top=1) 5.00ms graphics longest_run=1x"pixel 6800ca4531a415e8"'])
  assert.equal(a.status,'snapshot')
  assert.equal(b.line,4)
  assert.equal(b.metrics.heap_total_ms,1.75)
  assert.equal(b.metrics.aim_worst_ms,52)
  assert.equal(b.peak[0].cause,'Paging')
  assert.match(report(b),/6800ca4531a415e8/)
  assert.doesNotMatch(report(b),/private-name/)
  assert.match(diff(a,b),/fps_avg \| 24 \| 41 \| 17 \| >=40 \| met/)
  assert.match(diff(a,b),/prep_ms .*unknown/)
})

test('missing measurements stay unknown and sampled spans stay separate',async()=>{
  const [a,b]=await analyze(['DAIRI-BUILD-ID:abc;', 'card profile: top=',
    'SESSION SUMMARY: aim_windows=0 aim_max_us=0',
    'DAIRI-BUILD-ID:def;', 'card profile: top=',
    'card profile: barrier_calls_per_frame=12 top=1) 5.00ms graphics longest_run=1x"pixel 6800ca4531a415e8" first_spans_us=[120 compute 1111111111111111]',
    'SESSION SUMMARY: aim_windows=3 aim_max_us=47000 pso_post_waits=2 frames=10 queue_executes=200'])
  assert.equal(a.metrics.barrier_calls_per_frame,undefined)
  assert.equal(a.metrics.aim_worst_ms,undefined)
  assert.equal(b.metrics.barrier_calls_per_frame,12)
  assert.equal(b.metrics.aim_worst_ms,47)
  assert.equal(b.metrics.executes_per_frame,20)
  assert.equal(b.spans['compute-1111111111111111'].sum,120)
  assert.deepEqual(Object.keys(b.lists),['- pixel-6800ca4531a415e8'])
  assert.match(report(b),/pso_post_waits=2/)
})

test('gameplay-scoped metrics, latency availability and FG gate labels',async()=>{
  const [a,b]=await analyze([
    'DAIRI-BUILD-ID:g1;',
    'SESSION SUMMARY: latency_available=0 latency_avg_ms=0 latency_p99_ms=0 latency_non_gameplay=42',
    'DAIRI-BUILD-ID:g2;',
    'SESSION SUMMARY: latency_available=1 latency_avg_ms=32 latency_p99_ms=54 latency_non_gameplay=12 gameplay_intervals=100 gameplay_frames=101 gameplay_prep_us_avg=4200 gameplay_card_frame_us_avg=19500 frame_generation_requested_x=4 frame_generation_advertised_x=2 frame_generation_effective_x=0 frame_generation_gate_reason=3'
  ])
  const ra=report(a)
  assert.match(ra,/latency=unavailable/)
  assert.doesNotMatch(ra,/latency_avg_ms=/)
  assert.match(ra,/latency_non_gameplay=42/)
  const rb=report(b)
  assert.match(rb,/latency_avg_ms=32/)
  assert.match(rb,/gameplay_prep_us_avg=4200/)
  assert.match(rb,/gameplay_card_frame_us_avg=19500/)
  assert.match(rb,/fg_gate=paused_base_fps/)
})
