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
