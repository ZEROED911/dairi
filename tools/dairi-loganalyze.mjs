// node tools/dairi-loganalyze.mjs launcher.log [first-line second-line]
// No paths, free-form log text, account names or thread names in reports.
import { createReadStream } from 'node:fs'
import { createInterface } from 'node:readline'
import { pathToFileURL } from 'node:url'

const goals = {
  fps_avg:40, fps_med:35, fps_low1:22, severe_per_min:-0.3, longest_ms:-250,
  private_mb_most:-18000, commit_free_least_mb:8000, arena_fresh_mb:-34332.4,
  card_frame_us_avg:-18000, prep_ms:-5, cpu_busy_avg_pct:-60, cpu_saturated_pct:-15,
  dstorage_blocked_reads_late:-1605.4, dstorage_read_most_ms:-100, cpu_detile_pct:-5,
  governor_yield_most_us:-4000, latency_avg_ms:-30, latency_p99_ms:-60,
  heap_total_ms:-3, barrier_calls_per_frame:-600, executes_per_frame:-60, aim_worst_ms:-50
}
const fields = s => Object.fromEntries([...s.matchAll(/\b(\w+)="?(-?\d+(?:\.\d+)?)/g)].map(m => [m[1], Number(m[2])]))
const round = n => Math.round(n*100)/100
function add(table,key,n,c=0) {
  const x=table[key] ??= {sum:0, count:0, max:0, calls:0}
  x.sum+=n
  x.calls+=c
  x.count++
  x.max=Math.max(x.max,n)
}
function finish(s) {
  const v=s.metrics
  if (v.secs>0) v.severe_per_min=v.severe_hitches*60/v.secs
  if (v.cpu_detiles+v.gpu_detiles>0) v.cpu_detile_pct=100*v.cpu_detiles/(v.cpu_detiles+v.gpu_detiles)
  if (v.frames>0 && v.queue_executes!=null) v.executes_per_frame=v.queue_executes/v.frames
  if (s.barrierSamples) v.barrier_calls_per_frame=s.barriers/s.barrierSamples
  if (v.aim_windows>0 && v.aim_max_us>0) v.aim_worst_ms=Math.max(v.aim_worst_ms??0,v.aim_max_us/1000)
  if (s.prepCount) v.heap_total_ms=((s.parts.heap?.sum??0)+(s.parts.heap_early?.sum??0))/s.prepCount
  for (const [k,n] of Object.entries(v)) if(!Number.isFinite(n)) delete v[k]
  return s
}
export async function analyze(lines) {
  const runs=[]
  let s,i=0
  for await (const line of lines) {
    ++i
    const build=/DAIRI-BUILD-ID:([\w.-]+);/.exec(line)
    if (build) {
      s={line:i,id:build[1], metrics:{}, status:'incomplete', causes:Object.create(null), parts:Object.create(null),
        spans:Object.create(null), lists:Object.create(null), cards:0, barrierSamples:0, barriers:0, prepCount:0, memory:[], aim:[], psoStalls:0, waits:0, maxPso:0, peak:[]}
      runs.push(s)
    }
    if (!s) continue
    s.end=i
    const v=s.metrics
    if (/SESSION (SUMMARY|SO FAR):/.test(line)) {
      Object.assign(v,fields(line))
      s.limit=/\blimit=(\w+)/.exec(line)?.[1]
      s.status=line.includes('SESSION SUMMARY:')?'final':'snapshot'
    } else if (line.includes('hitch: who held it:')) {
      const kind=/cause=(\w+)/.exec(line)?.[1]??'Unknown'
      s.causes[kind]=(s.causes[kind]??0)+1
      if(s.peak.some(p=>p.ms===fields(line).dt_ms)) {
        const p=s.peak.find(p=>p.ms===fields(line).dt_ms && !p.cause)
        if(p)p.cause=kind
      }
    } else if (line.includes('frame interval exceeded threshold')) {
      const f=fields(line)
      if (f.pso_wait_ms>0) s.waits++
      if (f.dt_ms>0) {
        s.peak.push({line:i,ms:f.dt_ms,thin:f.thin_wait_ms,rest:f.unaccounted_ms,gpu:f.gpu_wait_ms})
        s.peak.sort((a,b)=>b.ms-a.ms)
        s.peak.length=Math.min(3,s.peak.length)
        v.longest_ms=s.peak[0].ms
      }
    } else if (line.includes('hitch summary')) {
      s.maxPso=Math.max(s.maxPso,fields(line).max_pso_wait_ms??0)
    } else if (line.includes('pipeline: stall on')) s.psoStalls++
    else if (line.includes('prep parts:')) {
      s.prepCount++
      for(const [,k,t,c] of line.matchAll(/(\w+)=([\d.]+)\/([\d.]+)/g)) add(s.parts,k,+t,+c)
    } else if (line.includes('card profile:')) {
      s.cards++
      const calls=fields(line.split(' top=')[0]).barrier_calls_per_frame
      if (calls!=null) { s.barrierSamples++; s.barriers+=calls }
      const items=line.split(' top=')[1]?.split(' | ')??[]
      for(const [j,item] of items.entries()) {
        const t=/\)\s+([\d.]+)ms/.exec(item)
        if(!t)continue
        const [list,spans]=item.split(' first_spans_us=')
        for(const [,us,stage,id] of (spans??'').matchAll(/(\d+) (?:draws: )?(vertex|pixel|compute|mesh) ([0-9a-f]{16})\b/g))
          add(s.spans,stage+'-'+id,+us,1)
        const key=[...list.matchAll(/\b(vertex|mesh|pixel|compute)\s+([0-9a-f]{16})\b/g)].map(m=>m[1]+'-'+m[2]).join('+')
        const target=/targets="(\d+x\d+ formats \[[\d, ]*\])/.exec(item)?.[1]??'-'
        add(s.lists,target+' '+(key||'unidentified'),+t[1],Number(j===0))
      }
    } else if (line.includes('memory: private_mb=')) {
      const f=fields(line)
      s.memory.push([i,f.private_mb,f.avail_commit_mb])
    } else if (line.includes('aim window')) {
      const f=fields(line)
      s.aim.push({line:i,...f})
      if(f.max_us!=null)v.aim_worst_ms=Math.max(v.aim_worst_ms??0,f.max_us/1000)
    }
  }
  return runs.map(finish)
}
function unavailableLatency(s) {
  return s.metrics.latency_available===0 ||
    (s.metrics.latency_available==null && s.metrics.latency_avg_ms===0 && s.metrics.latency_p99_ms===0)
}
const fgGateLabels = [
  'off', 'active', 'capped_by_capability', 'paused_base_fps',
  'paused_auto_latency', 'paused_auto_warmup', 'paused_menu',
  'paused_no_inputs', 'unavailable'
]
export function report(s) {
  const m=s.memory, curve=m.filter((_,i)=>i%Math.ceil(m.length/6)===0||i===m.length-1)
  const top=t=>Object.entries(t).sort((a,b)=>b[1].sum-a[1].sum).slice(0,10)
  const selected=Object.entries(s.metrics)
    .filter(([k])=>k in goals||/^(secs|frames|severe_hitches|image_boost_ups|psos_live|pso_waits|frame_variance_us2|first_post_startup_ms|over_100ms|over_250ms|commit_sweeps|compute_submissions|barrier_calls_saved|host_async_queue|title_async_setting|async_preserved|(?:graphics|compute)_(?:overlap_submissions|wait_\w+)|barrier_batch_\w+|(?:logger|log|pso_post|heap_direct|heap_snapshot|pad|aim|map_pan|thin|scheduler|timer|frame_generation|gameplay|latency)_\w+)$/.test(k))
    .filter(([k])=>!(/^latency_(avg|p99|most)_ms$/.test(k)&&unavailableLatency(s)))
  const fgGate=s.metrics.frame_generation_requested_x>0 && s.metrics.frame_generation_gate_reason!=null
    ? ' fg_gate='+(fgGateLabels[s.metrics.frame_generation_gate_reason]??s.metrics.frame_generation_gate_reason)
    : ''
  return [
    'Lines '+s.line+'-'+s.end+' '+s.id+' '+s.status+' limit='+(s.limit??'?'),
    selected.map(([k,v])=>k+'='+round(v)).join(' ')+(unavailableLatency(s)?' latency=unavailable':'')+fgGate,
    'Hitch observations '+JSON.stringify(s.causes)+' worst '+JSON.stringify(s.peak),
    'PSO stall lines='+s.psoStalls+' nonzero waits in logged hitches='+s.waits+' max reported ms='+s.maxPso,
    'Prep '+s.prepCount+' windows, mean ms/calls per frame (absent=0) '+top(s.parts).map(([k,x])=>k+'='+round(x.sum/s.prepCount)+'/'+round(x.calls/s.prepCount)).join(' '),
    'Card '+s.cards+' windows. Sampled list ms sum/max and first places, grouped by target and longest run, not shader self-time.',
    ...top(s.spans).map(([k,x])=>['first span us sum/max/count',round(x.sum),x.max,x.calls,k].join(' ')),
    ...top(s.lists).map(([k,x])=>[round(x.sum),x.max,x.calls,k].join(' ')),
    'Memory line/private/free commit MB '+curve.map(a=>a.join('/')).join(' '),
    'Aim windows='+s.aim.length+' worst five '+JSON.stringify(s.aim.slice().sort((a,b)=>b.max_us-a.max_us).slice(0,5))
  ].join('\n')
}
export function diff(a,b) {
  return ['Metric | '+a.line+' | '+b.line+' | change | target | result',...Object.entries(goals).map(([k,t])=>{
    const metric=s=>k.startsWith('latency_') && unavailableLatency(s)?undefined:s.metrics[k]
    const x=metric(a),y=metric(b), dir=Math.sign(t)
    return [k,x==null?'-':round(x),y==null?'-':round(y),x==null||y==null?'-':round(y-x),
      (t>0?'>=':'<=')+Math.abs(t),y==null?'unknown':dir*y>=dir*Math.abs(t)?'met':'miss'].join(' | ')
  })].join('\n')
}
if (process.argv[1] && import.meta.url===pathToFileURL(process.argv[1]).href) {
  const [file,...ids]=process.argv.slice(2)
  if(!file||![0,2].includes(ids.length))throw Error('Expected log [first-line second-line]')
  const runs=await analyze(createInterface({input:createReadStream(file),crlfDelay:Infinity}))
  const chosen=ids.length?ids.map(i=>runs.find(r=>r.line===Number(i))):runs
  if(!chosen.length||chosen.includes(undefined))throw Error('No matching session')
  for(const r of chosen)console.log(report(r))
  if(chosen.length>=2)console.log(diff(...chosen.slice(-2)))
}
