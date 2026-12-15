#requires -Version 5.1

<#
.SYNOPSIS
Summarizes a trace from scripts\profile-city.ps1: where the title's CPU went,
by thread group and by function, what its busiest thread waited for, and
which other programs used the machine.
.DESCRIPTION
Runs the Windows Performance Toolkit's xperf over the trace twice: once for
the CPU use per second, once for an event dump that is read as it is
produced and never written to disk. It writes next to the trace:
  <trace>.util.txt     CPU use per second, whole machine
  <trace>.report.txt   the report below; its head is printed too
The report holds: the machine's CPU by process; the process's threads and
thread groups (named by <trace>.threads.csv, which profile-city.ps1 writes;
unnamed threads are grouped by the module they started in); for each group
the functions and call stacks that took most samples; time in lock waits;
and, for the busiest thread (or -WaitThread), what it waited for, how long,
and which thread woke it.

Function names need symbols. Only local symbols are read by default:
-Build names the folder of the dairi.exe that ran (holding its dairi.pdb),
and -SymbolCache a folder of symbols already fetched (Microsoft's, for
system modules). Nothing is downloaded unless -Download is given, and then
for at most -DownloadMinutes. The script compares the PDB with the debug id
the recording holds and says plainly when they differ.

The release dairi.exe carries public symbols only; a build made with
CARGO_PROFILE_RELEASE_DEBUG=line-tables-only names every function.
.PARAMETER Trace
The .etl file profile-city.ps1 wrote.
.PARAMETER Process
The process to analyze. dairi.exe by default.
.PARAMETER Build
The folder holding the dairi.exe that was recorded and its dairi.pdb.
.PARAMETER SymbolCache
A local symbol cache folder (symbol-server layout). A folder in %TEMP% by default.
.PARAMETER Download
Allow symbols of system modules to be fetched from the Microsoft symbol
server, for at most -DownloadMinutes (30 by default).
.PARAMETER Top
How many rows of each table to keep.
.PARAMETER WaitThread
A thread id whose waits to explain. The busiest thread of the process by default.
.PARAMETER FromSecond
Analyze from this second of the trace (0 by default).
.PARAMETER ToSecond
Analyze up to this second of the trace (0: to its end).
.PARAMETER TimeoutMinutes
Stop xperf when it takes longer than this (20 by default).
.EXAMPLE
.\scripts\analyze-profile.ps1 -Trace .\dairi-city-20261215-101500.etl -Build C:\dairi
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$Trace,
    [string]$Process = 'dairi.exe',
    [string]$Build = '',
    [string]$SymbolCache = '',
    [switch]$Download,
    [ValidateRange(1, 240)]
    [int]$DownloadMinutes = 30,
    [ValidateRange(1, 200)]
    [int]$Top = 20,
    [int]$WaitThread = 0,
    [double]$FromSecond = 0,
    [double]$ToSecond = 0,
    [ValidateRange(1, 240)]
    [int]$TimeoutMinutes = 20
)

$ErrorActionPreference = 'Stop'

$Trace = [IO.Path]::GetFullPath($Trace)
if (-not (Test-Path -LiteralPath $Trace)) { throw "No trace at $Trace." }

$xperf = Get-Command xperf.exe -ErrorAction SilentlyContinue
if (-not $xperf) {
    $kit = Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10\Windows Performance Toolkit\xperf.exe'
    if (Test-Path -LiteralPath $kit) { $xperf = Get-Command $kit }
}
if (-not $xperf) {
    Write-Warning 'This PC has no Windows Performance Toolkit (xperf.exe), so the trace cannot be read here.'
    Write-Host 'The recording is complete and needs nothing else. To read it, copy the .etl and the .threads.csv'
    Write-Host 'beside it to a PC with the Windows Performance Toolkit (part of the Windows ADK) and run this'
    Write-Host 'script there, or open the .etl in Windows Performance Analyzer.'
    exit 2
}

Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Globalization;
using System.IO;
using System.Text;
using System.Threading;

public sealed class DairiKiller : IDisposable {
    readonly Timer timer;
    public volatile bool Fired;
    public DairiKiller(Process[] processes, TimeSpan limit) {
        timer = new Timer(delegate (object state) {
            Fired = true;
            foreach (Process p in processes) { try { if (!p.HasExited) p.Kill(); } catch (Exception) { } }
        }, null, limit, TimeSpan.FromMilliseconds(-1));
    }
    public void Dispose() { timer.Dispose(); }
}

public static class DairiTrace {
    // The debug id of a PDB, as the PDB info stream (stream 1) of its
    // multi-stream file holds it: 32 hex digits, a slash and the age.
    public static string PdbId(string path) {
        using (FileStream f = File.OpenRead(path)) {
            BinaryReader r = new BinaryReader(f);
            byte[] magic = r.ReadBytes(32);
            if (magic.Length < 32 || Encoding.ASCII.GetString(magic, 0, 24) != "Microsoft C/C++ MSF 7.00") return "";
            uint blockSize = r.ReadUInt32();
            r.ReadUInt32();
            r.ReadUInt32();
            uint dirBytes = r.ReadUInt32();
            r.ReadUInt32();
            uint mapBlock = r.ReadUInt32();
            int dirBlocks = (int)((dirBytes + blockSize - 1) / blockSize);
            f.Position = (long)mapBlock * blockSize;
            uint[] map = new uint[dirBlocks];
            for (int i = 0; i < dirBlocks; i++) map[i] = r.ReadUInt32();
            byte[] dir = new byte[dirBytes];
            for (int i = 0; i < dirBlocks; i++) {
                f.Position = (long)map[i] * blockSize;
                int n = (int)Math.Min((long)blockSize, (long)dirBytes - (long)i * blockSize);
                f.Read(dir, (int)((long)i * blockSize), n);
            }
            int p = 0;
            uint streams = BitConverter.ToUInt32(dir, p); p += 4;
            if (streams < 2) return "";
            uint[] sizes = new uint[streams];
            for (int i = 0; i < streams; i++) { sizes[i] = BitConverter.ToUInt32(dir, p); p += 4; }
            if (sizes[0] != 0xFFFFFFFF) p += (int)((sizes[0] + blockSize - 1) / blockSize) * 4;
            if (sizes[1] == 0xFFFFFFFF || sizes[1] < 28) return "";
            uint block = BitConverter.ToUInt32(dir, p);
            f.Position = (long)block * blockSize;
            byte[] head = r.ReadBytes(28);
            uint age = BitConverter.ToUInt32(head, 8);
            byte[] guid = new byte[16];
            Array.Copy(head, 12, guid, 0, 16);
            return new Guid(guid).ToString("N").ToUpperInvariant() + "/" + age.ToString(CultureInfo.InvariantCulture);
        }
    }

    static string Normalize(string signature, string age) {
        StringBuilder b = new StringBuilder();
        foreach (char c in signature) if (Uri.IsHexDigit(c)) b.Append(char.ToUpperInvariant(c));
        return b.ToString() + "/" + age.Trim();
    }

    sealed class Stk { public long Ts; public List<string> Frames = new List<string>(); }
    sealed class Pending { public long Ts; public string Leaf; public Th Thread; }
    sealed class Th {
        public long Samples; public string StartImage = "";
        public Dictionary<string, long> Leaves = new Dictionary<string, long>();
        public Dictionary<string, long> Stacks = new Dictionary<string, long>();
        public Dictionary<string, long> Modules = new Dictionary<string, long>();
        public Dictionary<string, long> Locks = new Dictionary<string, long>();
        public Dictionary<string, long[]> Waits = new Dictionary<string, long[]>();
        public Dictionary<string, long[]> Wakers = new Dictionary<string, long[]>();
        public long WaitedUs; public long Switches;
    }

    public sealed class Result {
        public string Report = "";
        public string RecordedId = "";
        public long Total;
        public long Named;
    }

    static void Bump(Dictionary<string, long> d, string k, long n) { long v; d.TryGetValue(k, out v); d[k] = v + n; }
    static void Bump2(Dictionary<string, long[]> d, string k, long us) {
        long[] v; if (!d.TryGetValue(k, out v)) { v = new long[2]; d[k] = v; }
        v[0]++; v[1] += us;
    }
    static string Module(string frame) { int bang = frame.IndexOf('!'); return bang < 0 ? frame : frame.Substring(0, bang); }
    // "mod!0xADDR" says only its module: a frame with no name has none to give.
    static string Pretty(string frame) {
        int bang = frame.IndexOf('!');
        if (bang < 0) return frame;
        return frame.Substring(bang + 1).StartsWith("0x", StringComparison.Ordinal) ? frame.Substring(0, bang) : frame;
    }
    static bool Kernelish(string frame) {
        string m = Module(frame).ToLowerInvariant();
        return m == "ntoskrnl.exe" || m == "ntdll.dll" || m == "kernelbase.dll" || m == "kernel32.dll" || m == "win32kfull.sys" || m == "win32kbase.sys" || m == "win32u.dll" || m == "hal.dll";
    }
    static string ProcName(string field) {
        string s = field.Trim();
        int open = s.LastIndexOf('(');
        return (open > 0 ? s.Substring(0, open) : s).Trim();
    }
    static readonly string[] LockFrames = new string[] {
        "KxWaitForLockOwnerShip", "RtlWaitOnAddress", "lock_contended", "RtlpWaitOnCriticalSection", "RtlpEnterCriticalSectionContended",
        "RtlAcquireSRWLockExclusive", "RtlAcquireSRWLockShared", "WaitOnAddress" };

    static string Frames(List<string> frames, int max, bool skipKernel) {
        StringBuilder sb = new StringBuilder();
        int shown = 0;
        for (int i = 0; i < frames.Count && shown < max; i++) {
            if (skipKernel && Kernelish(frames[i])) continue;
            if (shown > 0) sb.Append(" < ");
            sb.Append(Pretty(frames[i]));
            shown++;
        }
        return sb.ToString();
    }

    static void Attribute(Th t, string leaf, Stk st) {
        if (st == null || st.Frames.Count == 0) { Bump(t.Leaves, Pretty(leaf), 1); return; }
        Bump(t.Leaves, Pretty(st.Frames[0]), 1);
        Bump(t.Stacks, Frames(st.Frames, 5, false), 1);
        for (int i = 0; i < st.Frames.Count; i++) {
            for (int j = 0; j < LockFrames.Length; j++) {
                if (st.Frames[i].IndexOf(LockFrames[j], StringComparison.Ordinal) < 0) continue;
                string who = "";
                for (int u = i + 1; u < st.Frames.Count; u++) {
                    string fr = st.Frames[u];
                    if (Kernelish(fr) || fr.IndexOf("std::", StringComparison.Ordinal) >= 0 || fr.IndexOf("core::", StringComparison.Ordinal) >= 0) continue;
                    who = Pretty(fr);
                    break;
                }
                Bump(t.Locks, LockFrames[j] + " <- " + who, 1);
                return;
            }
        }
    }

    // Reads an event dump (xperf -a dumper). `names` maps thread ids to names.
    public static Result Analyze(TextReader input, string procName, IDictionary<int, string> names, int topN, int waitTid, long fromUs, long toUs) {
        Dictionary<int, Th> threads = new Dictionary<int, Th>();
        Dictionary<string, long> byProcess = new Dictionary<string, long>();
        Dictionary<int, Stk> done = new Dictionary<int, Stk>();      // the last complete stack of a thread
        Dictionary<int, Stk> building = new Dictionary<int, Stk>();  // the stack being read
        Dictionary<int, Pending> pending = new Dictionary<int, Pending>();
        Dictionary<int, long> waitStart = new Dictionary<int, long>();
        Dictionary<int, string> waitKey = new Dictionary<int, string>();
        long total = 0, mine = 0, tmin = long.MaxValue, tmax = 0, lines = 0, named = 0;
        string pn = procName.ToLowerInvariant();
        Result res = new Result();

        string line;
        while ((line = input.ReadLine()) != null) {
            lines++;
            int c0 = 0;
            while (c0 < line.Length && line[c0] == ' ') c0++;
            if (line.Length - c0 < 6) continue;
            char k = line[c0];
            if (k == 'S' && string.CompareOrdinal(line, c0, "SampledProfile,", 0, 15) == 0) {
                string[] f = line.Split(new char[] { ',' }, 9);
                long ts; int tid;
                if (f.Length < 8 || !long.TryParse(f[1].Trim(), out ts) || !int.TryParse(f[3].Trim(), out tid)) continue;
                if (ts < fromUs || (toUs > 0 && ts > toUs)) continue;
                if (ts < tmin) tmin = ts;
                if (ts > tmax) tmax = ts;
                total++;
                string pname = ProcName(f[2]);
                Bump(byProcess, pname, 1);
                if (pname.ToLowerInvariant() != pn) continue;
                mine++;
                Th t; if (!threads.TryGetValue(tid, out t)) { t = new Th(); threads[tid] = t; }
                t.Samples++;
                if (t.StartImage.Length == 0) t.StartImage = Module(f[6].Trim());
                string leaf = f[7].Trim();
                Bump(t.Modules, Module(leaf), 1);
                if (leaf.IndexOf('!') > 0 && !leaf.Substring(leaf.IndexOf('!') + 1).StartsWith("0x", StringComparison.Ordinal)) named++;
                Complete(tid, building, done, pending);
                Pending old;
                if (pending.TryGetValue(tid, out old)) Attribute(old.Thread, old.Leaf, null);
                Stk sd;
                if (done.TryGetValue(tid, out sd) && sd.Ts == ts) { Attribute(t, leaf, sd); pending.Remove(tid); }
                else { Pending pd = new Pending(); pd.Ts = ts; pd.Leaf = leaf; pd.Thread = t; pending[tid] = pd; }
            } else if (k == 'S' && string.CompareOrdinal(line, c0, "Stack,", 0, 6) == 0) {
                string[] f = line.Split(new char[] { ',' }, 6);
                long ts; int tid, no;
                if (f.Length < 6 || !long.TryParse(f[1].Trim(), out ts) || !int.TryParse(f[2].Trim(), out tid) || !int.TryParse(f[3].Trim(), out no)) continue;
                Stk b;
                if (!building.TryGetValue(tid, out b)) { b = new Stk(); building[tid] = b; b.Ts = ts; }
                if (b.Ts != ts) { Complete(tid, building, done, pending); b = new Stk(); b.Ts = ts; building[tid] = b; }
                b.Frames.Add(f[5].Trim());
            } else if (k == 'C' && string.CompareOrdinal(line, c0, "CSwitch,", 0, 8) == 0) {
                string[] f = line.Split(new char[] { ',' }, 15);
                long ts; int ntid, otid;
                if (f.Length < 14 || !long.TryParse(f[1].Trim(), out ts) || !int.TryParse(f[3].Trim(), out ntid) || !int.TryParse(f[9].Trim(), out otid)) continue;
                if (ts < fromUs || (toUs > 0 && ts > toUs)) continue;
                Th nt; long t0;
                if (threads.TryGetValue(ntid, out nt) && waitStart.TryGetValue(ntid, out t0)) {
                    long us = ts - t0;
                    string key; waitKey.TryGetValue(ntid, out key);
                    Bump2(nt.Waits, key ?? "?", us);
                    nt.WaitedUs += us;
                    waitStart.Remove(ntid);
                }
                if (ProcName(f[8]).ToLowerInvariant() != pn) continue;
                Complete(otid, building, done, pending);
                Th ot; if (!threads.TryGetValue(otid, out ot)) { ot = new Th(); threads[otid] = ot; }
                ot.Switches++;
                if (f[12].Trim() != "Waiting") continue;
                Stk ls; done.TryGetValue(otid, out ls);
                string where = "(no stack)";
                if (ls != null && ts - ls.Ts >= 0 && ts - ls.Ts < 2000) {
                    string api = "";
                    for (int i = 0; i < ls.Frames.Count && api.Length == 0; i++) {
                        string fr = ls.Frames[i];
                        string fn = fr.Substring(fr.IndexOf('!') + 1);
                        if (Kernelish(fr) && (fn.StartsWith("Nt", StringComparison.Ordinal) || fn.StartsWith("Zw", StringComparison.Ordinal)) && (fn.IndexOf("Wait", StringComparison.Ordinal) >= 0 || fn.IndexOf("Delay", StringComparison.Ordinal) >= 0)) api = fn;
                    }
                    where = (api.Length > 0 ? api : "?") + " | " + Frames(ls.Frames, 4, true);
                }
                waitStart[otid] = ts;
                waitKey[otid] = f[13].Trim() + " | " + where;
            } else if (k == 'R' && string.CompareOrdinal(line, c0, "ReadyThread,", 0, 12) == 0) {
                string[] f = line.Split(new char[] { ',' }, 10);
                long ts; int wtid, rtid;
                if (f.Length < 7 || !long.TryParse(f[1].Trim(), out ts) || !int.TryParse(f[3].Trim(), out wtid) || !int.TryParse(f[5].Trim(), out rtid)) continue;
                if (ts < fromUs || (toUs > 0 && ts > toUs)) continue;
                if (ProcName(f[4]).ToLowerInvariant() != pn) continue;
                Complete(wtid, building, done, pending);
                Th rt; if (!threads.TryGetValue(rtid, out rt)) { rt = new Th(); threads[rtid] = rt; }
                Stk ws; done.TryGetValue(wtid, out ws);
                string who = ProcName(f[2]) + " " + wtid.ToString(CultureInfo.InvariantCulture);
                string wname;
                if (names != null && names.TryGetValue(wtid, out wname) && wname.Length > 0) who = ProcName(f[2]) + " '" + wname + "'";
                string frames = (ws != null && ts - ws.Ts >= 0 && ts - ws.Ts < 2000) ? Frames(ws.Frames, 4, true) : "";
                Bump2(rt.Wakers, who + " | " + frames, 0);
            } else if (k == 'D' && string.CompareOrdinal(line, c0, "DbgId/RSDS,", 0, 11) == 0 && line.IndexOf("dairi.pdb", StringComparison.OrdinalIgnoreCase) >= 0 && res.RecordedId.Length == 0) {
                string[] f = line.Split(new char[] { ',' }, 8);
                if (f.Length >= 7) res.RecordedId = Normalize(f[4], f[5]);
            }
        }
        List<int> open = new List<int>(building.Keys);
        foreach (int tid in open) Complete(tid, building, done, pending);
        foreach (KeyValuePair<int, Pending> kv in pending) Attribute(kv.Value.Thread, kv.Value.Leaf, null);

        StringBuilder o = new StringBuilder();
        double span = tmax > tmin ? (tmax - tmin) / 1e6 : 0;
        o.AppendLine("Trace span " + span.ToString("F1", CultureInfo.InvariantCulture) + " s; " + lines.ToString(CultureInfo.InvariantCulture) + " event lines read");
        o.AppendLine("CPU samples " + total.ToString(CultureInfo.InvariantCulture) + " in all, " + mine.ToString(CultureInfo.InvariantCulture) + " in " + procName
            + " (" + (total > 0 ? (100.0 * mine / total).ToString("F1", CultureInfo.InvariantCulture) : "0") + "% of the machine's busy samples); "
            + (mine > 0 ? (100.0 * named / mine).ToString("F0", CultureInfo.InvariantCulture) : "0") + "% of them name a function");
        o.AppendLine();
        o.AppendLine("== The machine, by process (share of all CPU samples) ==");
        List<KeyValuePair<string, long>> ps = new List<KeyValuePair<string, long>>(byProcess);
        ps.Sort(delegate (KeyValuePair<string, long> a, KeyValuePair<string, long> b) { return b.Value.CompareTo(a.Value); });
        for (int i = 0; i < ps.Count && i < topN; i++)
            o.AppendLine(string.Format(CultureInfo.InvariantCulture, "  {0,6:F2}%  {1}", 100.0 * ps[i].Value / Math.Max(1, total), ps[i].Key));

        Dictionary<string, Th> groups = new Dictionary<string, Th>();
        Dictionary<string, int> counts = new Dictionary<string, int>();
        foreach (KeyValuePair<int, Th> kv in threads) {
            string g = GroupOf(kv.Key, kv.Value, names);
            Th acc; if (!groups.TryGetValue(g, out acc)) { acc = new Th(); groups[g] = acc; counts[g] = 0; }
            counts[g]++;
            acc.Samples += kv.Value.Samples;
            Merge(acc.Leaves, kv.Value.Leaves); Merge(acc.Stacks, kv.Value.Stacks); Merge(acc.Locks, kv.Value.Locks);
        }
        List<KeyValuePair<string, Th>> gs = new List<KeyValuePair<string, Th>>(groups);
        gs.Sort(delegate (KeyValuePair<string, Th> a, KeyValuePair<string, Th> b) { return b.Value.Samples.CompareTo(a.Value.Samples); });
        o.AppendLine();
        o.AppendLine("== Thread groups of " + procName + " (share of all CPU samples) ==");
        foreach (KeyValuePair<string, Th> g in gs)
            o.AppendLine(string.Format(CultureInfo.InvariantCulture, "  {0,6:F2}%  {1,3} thread(s)  {2}", 100.0 * g.Value.Samples / Math.Max(1, total), counts[g.Key], g.Key));

        o.AppendLine();
        o.AppendLine("== Busiest threads (share of one core over the span) ==");
        List<KeyValuePair<int, Th>> ts2 = new List<KeyValuePair<int, Th>>(threads);
        ts2.Sort(delegate (KeyValuePair<int, Th> a, KeyValuePair<int, Th> b) { return b.Value.Samples.CompareTo(a.Value.Samples); });
        for (int i = 0; i < ts2.Count && i < topN; i++) {
            Th t = ts2[i].Value;
            string nm; string name = (names != null && names.TryGetValue(ts2[i].Key, out nm)) ? nm : "";
            o.AppendLine(string.Format(CultureInfo.InvariantCulture, "  tid {0,6}  {1,6:F1}% of a core  {2,6} switches  '{3}'  started in {4}  mostly {5}",
                ts2[i].Key, span > 0 ? 100.0 * t.Samples / (span * 1000.0) : 0, t.Switches, name, t.StartImage, TopKeys(t.Modules, 3)));
        }
        foreach (KeyValuePair<string, Th> g in gs) {
            if (g.Value.Samples < Math.Max(20, total / 400)) continue;
            o.AppendLine();
            o.AppendLine("== Group " + g.Key + " (" + counts[g.Key].ToString(CultureInfo.InvariantCulture) + " thread(s), " + g.Value.Samples.ToString(CultureInfo.InvariantCulture) + " samples) ==");
            o.AppendLine(" leaf functions (share of all CPU samples, samples):");
            Rows(o, g.Value.Leaves, total, topN);
            o.AppendLine(" hottest stacks (leaf < caller < ...):");
            Rows(o, g.Value.Stacks, total, 6);
            if (g.Value.Locks.Count > 0) {
                o.AppendLine(" samples inside a lock wait (the wait frame <- our first caller):");
                Rows(o, g.Value.Locks, total, 6);
            }
        }

        int target = waitTid;
        if (target == 0) {
            long best = -1;
            foreach (KeyValuePair<int, Th> kv in threads) if (kv.Value.Samples > best) { best = kv.Value.Samples; target = kv.Key; }
        }
        Th w;
        if (threads.TryGetValue(target, out w)) {
            string nm; string name = (names != null && names.TryGetValue(target, out nm)) ? nm : "";
            long waits = 0; foreach (long[] v in w.Waits.Values) waits += v[0];
            o.AppendLine();
            o.AppendLine("== What thread " + target.ToString(CultureInfo.InvariantCulture) + " '" + name + "' waited for ==");
            o.AppendLine(string.Format(CultureInfo.InvariantCulture, " {0} waits, {1:F1} ms in all, {2:F1}% of the span (wait reason | system call | our frames)", waits, w.WaitedUs / 1000.0, span > 0 ? 100.0 * w.WaitedUs / (span * 1e6) : 0));
            List<KeyValuePair<string, long[]>> ws2 = new List<KeyValuePair<string, long[]>>(w.Waits);
            ws2.Sort(delegate (KeyValuePair<string, long[]> a, KeyValuePair<string, long[]> b) { return b.Value[1].CompareTo(a.Value[1]); });
            for (int i = 0; i < ws2.Count && i < topN; i++)
                o.AppendLine(string.Format(CultureInfo.InvariantCulture, "  {0,9:F1} ms  {1,6} waits  avg {2,7:F0} us  {3}", ws2[i].Value[1] / 1000.0, ws2[i].Value[0], ws2[i].Value[1] / Math.Max(1.0, (double)ws2[i].Value[0]), ws2[i].Key));
            o.AppendLine(" woken by (waker thread | its frames at the wake):");
            List<KeyValuePair<string, long[]>> wk = new List<KeyValuePair<string, long[]>>(w.Wakers);
            wk.Sort(delegate (KeyValuePair<string, long[]> a, KeyValuePair<string, long[]> b) { return b.Value[0].CompareTo(a.Value[0]); });
            for (int i = 0; i < wk.Count && i < topN; i++)
                o.AppendLine(string.Format(CultureInfo.InvariantCulture, "  {0,6}  {1}", wk[i].Value[0], wk[i].Key));
        }
        res.Report = o.ToString();
        res.Total = total;
        res.Named = mine > 0 ? named : 0;
        return res;
    }

    // A thread's stack is complete: it is the one a sample waiting for it
    // was taken with, or the latest one for the next wait to read.
    static void Complete(int tid, Dictionary<int, Stk> building, Dictionary<int, Stk> done, Dictionary<int, Pending> pending) {
        Stk b;
        if (!building.TryGetValue(tid, out b) || b.Frames.Count == 0) return;
        building.Remove(tid);
        Pending p;
        if (pending.TryGetValue(tid, out p) && p.Ts == b.Ts) {
            Attribute(p.Thread, p.Leaf, b);
            pending.Remove(tid);
        }
        done[tid] = b;
    }

    static void Merge(Dictionary<string, long> into, Dictionary<string, long> from) { foreach (KeyValuePair<string, long> kv in from) Bump(into, kv.Key, kv.Value); }
    static string TopKeys(Dictionary<string, long> d, int n) {
        List<KeyValuePair<string, long>> l = new List<KeyValuePair<string, long>>(d);
        l.Sort(delegate (KeyValuePair<string, long> a, KeyValuePair<string, long> b) { return b.Value.CompareTo(a.Value); });
        StringBuilder sb = new StringBuilder();
        for (int i = 0; i < l.Count && i < n; i++) { if (i > 0) sb.Append(", "); sb.Append(l[i].Key); }
        return sb.ToString();
    }
    static void Rows(StringBuilder o, Dictionary<string, long> d, long total, int n) {
        List<KeyValuePair<string, long>> l = new List<KeyValuePair<string, long>>(d);
        l.Sort(delegate (KeyValuePair<string, long> a, KeyValuePair<string, long> b) { return b.Value.CompareTo(a.Value); });
        for (int i = 0; i < l.Count && i < n; i++)
            o.AppendLine(string.Format(CultureInfo.InvariantCulture, "  {0,6:F2}%  {1,6}  {2}", 100.0 * l[i].Value / Math.Max(1, total), l[i].Value, l[i].Key));
    }
    static string GroupOf(int tid, Th t, IDictionary<int, string> names) {
        string nm;
        if (names != null && names.TryGetValue(tid, out nm) && nm.Length > 0) {
            // "larp-list-3" and "larp-list-4" are one group: the number goes.
            int end = nm.Length;
            while (end > 0 && (char.IsDigit(nm[end - 1]) || nm[end - 1] == '-' || nm[end - 1] == '#' || nm[end - 1] == ' ')) end--;
            return end > 0 ? nm.Substring(0, end) : nm;
        }
        string start = t.StartImage.ToLowerInvariant();
        if (start.StartsWith("larp-image", StringComparison.Ordinal)) return "title (unnamed)";
        return "unnamed, started in " + (start.Length > 0 ? start : "?");
    }
}
'@

# --- inputs -----------------------------------------------------------------
$names = New-Object 'System.Collections.Generic.Dictionary[int,string]'
$namesFile = [IO.Path]::ChangeExtension($Trace, 'threads.csv')
if (Test-Path -LiteralPath $namesFile) {
    foreach ($row in Import-Csv -LiteralPath $namesFile) {
        if ($row.Name) { $names[[int]$row.Tid] = [string]$row.Name }
    }
    Write-Host "Thread names: $($names.Count) from $namesFile"
} else {
    Write-Warning "No ${namesFile}: threads are grouped by the module they started in."
}

if (-not $SymbolCache) { $SymbolCache = Join-Path ([IO.Path]::GetTempPath()) 'dairi-symbols' }
New-Item -ItemType Directory -Force -Path $SymbolCache | Out-Null

$searchPath = @()
$pdbId = ''
if ($Build) {
    $pdb = Join-Path $Build 'dairi.pdb'
    if (Test-Path -LiteralPath $pdb) {
        $pdbId = [DairiTrace]::PdbId($pdb)
        Write-Host "dairi.pdb debug id: $pdbId"
        $searchPath += $Build
    } else {
        Write-Warning "No dairi.pdb in ${Build}."
    }
}
if ($Download) {
    $searchPath += "srv*$SymbolCache*https://msdl.microsoft.com/download/symbols"
} else {
    $searchPath += "srv*$SymbolCache"
}
$env:_NT_SYMBOL_PATH = ($searchPath -join ';')
$debuggers = Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10\Debuggers\x64'
if (Test-Path -LiteralPath (Join-Path $debuggers 'symsrv.dll')) { $env:PATH = "$debuggers;$env:PATH" }

function Start-Xperf([string[]]$Arguments) {
    $info = New-Object Diagnostics.ProcessStartInfo
    $info.FileName = $xperf.Source
    $info.Arguments = ($Arguments | ForEach-Object { if ($_ -match '\s') { '"' + $_ + '"' } else { $_ } }) -join ' '
    $info.UseShellExecute = $false
    $info.RedirectStandardOutput = $true
    $info.RedirectStandardError = $true
    $info.CreateNoWindow = $true
    $started = [Diagnostics.Process]::Start($info)
    # xperf says a lot on stderr; it is read away so that it never blocks.
    $null = $started.StandardError.ReadToEndAsync()
    $started
}

$limit = [TimeSpan]::FromMinutes($(if ($Download) { $DownloadMinutes } else { $TimeoutMinutes }))
$fromUs = [long]($FromSecond * 1e6)
$toUs = [long]($ToSecond * 1e6)

# 1. CPU use per second of the whole machine; no symbols involved.
Write-Host 'xperf -a profile -util: CPU use per second'
$first = Start-Xperf @('-i', $Trace, '-a', 'profile', '-util')
$killer = [DairiKiller]::new([Diagnostics.Process[]]@($first), $limit)
$utilText = $first.StandardOutput.ReadToEnd()
$first.WaitForExit()
$killer.Dispose()
$utilFile = "$Trace.util.txt"
[IO.File]::WriteAllText($utilFile, $utilText)

# 2. The event dump with symbols, read as it is produced.
$dump = @('-i', $Trace, '-symbols', '-a', 'dumper')
if ($fromUs -gt 0 -or $toUs -gt 0) {
    $dump += @('-range', "$fromUs")
    if ($toUs -gt 0) { $dump += "$toUs" }
}
Write-Host 'xperf -a dumper: threads, stacks and waits (minutes for a long trace)'
$second = Start-Xperf $dump
$killer = [DairiKiller]::new([Diagnostics.Process[]]@($second), $limit)
try {
    $result = [DairiTrace]::Analyze($second.StandardOutput, $Process, $names, $Top, $WaitThread, $fromUs, $toUs)
} finally {
    $timedOut = $killer.Fired
    $killer.Dispose()
    try { if (-not $second.HasExited) { $second.Kill() } } catch { }
}

$head = New-Object System.Collections.Generic.List[string]
if ($timedOut) {
    $head.Add("WARNING: xperf was stopped after $($limit.TotalMinutes) minutes; the report holds what was read before. Without -Download only local symbols are used; with it, give -SymbolCache a folder to keep what is fetched.")
}
if ($Build -and $pdbId) {
    if ($result.RecordedId -and $result.RecordedId -ne $pdbId) {
        $head.Add("WARNING: the recording ran a dairi.exe with debug id $($result.RecordedId), but ${Build}\dairi.pdb has id $pdbId. Its function names do not apply; use the PDB that was built with the recorded dairi.exe.")
    } elseif ($result.RecordedId) {
        $head.Add("Symbols: ${Build}\dairi.pdb matches the recorded dairi.exe (debug id $pdbId).")
    } else {
        $head.Add("Symbols: dairi.pdb id $pdbId; the recording holds no debug id of dairi.exe to compare it with.")
    }
} elseif (-not $Build) {
    $head.Add('Symbols: no -Build given; names of the layer are those of public symbols, if any.')
}
$report = (($head + $result.Report) -join "`r`n")
$out = "$Trace.report.txt"
[IO.File]::WriteAllText($out, $report)
Write-Host ''
$report -split "`r?`n" | Select-Object -First 70 | ForEach-Object { Write-Host $_ }
Write-Host ''
Write-Host 'Full report:'
Write-Host "  $out"
Write-Host "  $utilFile"
