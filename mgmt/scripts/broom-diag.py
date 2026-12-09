#!/usr/bin/env python3
# broom-diag.py - Broom hardware diagnostics, the agent. Runs on the PC under test, started by the diagnostics golden
# (broom-diag.sh) with the run the server holds for this machine:
#   python3 -u broom-diag.py <server> <run id> <minutes> <tests: ram,cpu,gpu,net> <after: restart|off> <boot number>
# Nothing is kept here: every result, reading and kernel message goes to the server the moment it exists
# (POST /api/diag/event?run=<id>, one JSON object a line, written to disk there before it answers). A PC that hangs,
# restarts or dies in a test leaves everything up to that moment; "at" in each event says what it was doing.
# Python 3 standard library only; the tools it drives (dmidecode, stress-ng, nvidia-smi, memtest_vulkan, vkmark ...)
# are in the golden - a missing one is reported and its test skipped, never an error of the run.
import glob
import json
import mmap
import os
import re
import shutil
import signal
import socket
import struct
import subprocess
import sys
import threading
import time
import urllib.request


# ---------- the graphics-memory test, as a process of its own (`broom-diag.py --vram <seconds>`) ----------
# The card writes patterns into its own memory and reads them back itself (OpenCL, through NVIDIA's driver): every
# buffer is filled, then - after all the others were filled - compared on the card. A crash of the driver in here ends
# this process, not the agent. One line per pass on stdout; "VRAM-RESULT ..." last.

VRAM_CL = r"""
inline uint mix(uint x) { x ^= x >> 16; x *= 0x7feb352dU; x ^= x >> 15; x *= 0x846ca68bU; x ^= x >> 16; return x; }
inline uint want(uint i, uint seed, uint mode) {
    return mode == 0 ? mix(i ^ seed) : mode == 1 ? ~mix(i ^ seed) : mode == 2 ? i + seed
         : mode == 3 ? (1u << ((i + seed) & 31)) : mode == 4 ? ~(1u << ((i + seed) & 31))
         : (((i + seed) & 1) ? 0xAAAAAAAAU : 0x55555555U);
}
__kernel void fill(__global uint *b, uint seed, uint mode) {
    uint i = (uint)get_global_id(0);
    b[i] = want(i, seed, mode);
}
__kernel void check(__global const uint *b, uint seed, uint mode, __global volatile uint *bad) {
    uint i = (uint)get_global_id(0);
    uint v = want(i, seed, mode);
    if (b[i] != v) { if (atomic_inc(&bad[0]) == 0) { bad[1] = i; bad[2] = b[i] ^ v; } }
}
"""
VRAM_MODES = ["random", "random inverted", "address", "walking one", "walking zero", "checkerboard"]


def vram_main(secs):
    import numpy as np
    import pyopencl as cl
    devs = [d for p in cl.get_platforms() for d in p.get_devices() if d.type & cl.device_type.GPU]
    if not devs:
        print("VRAM-NONE OpenCL sees no graphics card")
        return 3
    dev = devs[0]
    ctx = cl.Context([dev])
    q = cl.CommandQueue(ctx)
    prg = cl.Program(ctx, VRAM_CL).build()
    fill, check = cl.Kernel(prg, "fill"), cl.Kernel(prg, "check")
    free_mb = None
    try:
        r = subprocess.run(["nvidia-smi", "--query-gpu=memory.total,memory.used", "--format=csv,noheader,nounits"],
                           capture_output=True, text=True, timeout=15).stdout.split("\n")[0].split(",")
        free_mb = int(float(r[0])) - int(float(r[1]))
    except Exception:
        pass
    if free_mb is None:
        free_mb = dev.global_mem_size >> 20
    target = max(64, free_mb - 384) << 20      # the rest stays for the driver itself
    chunk = min(dev.max_mem_alloc_size, 512 << 20, target) & ~((4 << 20) - 1)
    print("card: %s, %d MB free of %d MB, testing in buffers of %d MB" % (
        dev.name.strip(), free_mb, dev.global_mem_size >> 20, chunk >> 20), flush=True)
    bad = cl.Buffer(ctx, cl.mem_flags.READ_WRITE | cl.mem_flags.COPY_HOST_PTR, hostbuf=np.zeros(4, np.uint32))
    bufs = []
    while (len(bufs) + 1) * chunk <= target:
        try:
            b = cl.Buffer(ctx, cl.mem_flags.READ_WRITE, chunk)
            fill(q, (chunk // 4,), None, b, np.uint32(len(bufs)), np.uint32(0))   # memory is given on first use
            q.finish()
            bufs.append(b)
        except cl.Error as x:
            print("the card gave no more memory after %d MB (%s)" % (len(bufs) * chunk >> 20, str(x).strip()[:80]),
                  flush=True)
            break
    if not bufs:
        print("VRAM-NONE the card gave no memory to test")
        return 3
    mb = len(bufs) * chunk >> 20
    try:
        used = subprocess.run(["nvidia-smi", "--query-gpu=memory.used", "--format=csv,noheader,nounits"],
                              capture_output=True, text=True, timeout=15).stdout.split("\n")[0].strip()
        print("holding %d MB in %d buffers; the card reports %s MB in use" % (mb, len(bufs), used), flush=True)
    except Exception:
        pass
    def one(mode, seed, seed_check=None):
        """Every buffer filled, then every buffer compared on the card: (wrong words, first wrong word, its bits)."""
        for i, b in enumerate(bufs):
            fill(q, (chunk // 4,), None, b, np.uint32(seed ^ i), np.uint32(mode))
        q.finish()
        cl.enqueue_copy(q, bad, np.zeros(4, np.uint32)).wait()
        for i, b in enumerate(bufs):
            check(q, (chunk // 4,), None, b, np.uint32((seed if seed_check is None else seed_check) ^ i),
                  np.uint32(mode), bad)
        q.finish()
        got = np.zeros(4, np.uint32)
        cl.enqueue_copy(q, got, bad).wait()
        return int(got[0]), int(got[1]), int(got[2])

    # The test tested: compared against another pattern than the one written, every word must come back wrong.
    # (A driver that skipped the work, or a comparison that never runs, would report a perfect card.)
    words = len(bufs) * (chunk // 4)
    wrong = one(0, 0x1234, 0x4321)[0]
    if wrong < words * 0.99:
        print("VRAM-NONE self-check failed: a wrong pattern was noticed in %d of %d words only" % (wrong, words))
        return 3
    print("self-check ok: a deliberately wrong pattern is noticed in all %d MB" % mb, flush=True)
    end, n, errors, first = time.monotonic() + secs, 0, 0, ""
    told, since = time.monotonic(), 0
    while True:
        mode = n % len(VRAM_MODES)
        seed = (n * 0x9E3779B1 + 12345) & 0xFFFFFFFF
        got = one(mode, seed)
        n += 1
        if got[0]:
            errors += got[0]
            first = first or "pattern %s: word %d read back with bits %08x wrong" % (VRAM_MODES[mode], got[1], got[2])
            print("VRAM-ERROR pass %d (%s): %d wrong words, e.g. word %d, wrong bits %08x" % (
                n, VRAM_MODES[mode], got[0], got[1], got[2]), flush=True)
        over = time.monotonic() >= end and n >= len(VRAM_MODES)
        if over or time.monotonic() - told >= 10:
            print("passes %d-%d: %d MB written and read back each time (6 patterns in turn), %d wrong words so far" % (
                since + 1, n, mb, errors), flush=True)
            told, since = time.monotonic(), n
        if over or time.monotonic() >= end + 300:   # a very slow card: every pattern once, but not for ever
            break
    print("VRAM-RESULT mb=%d passes=%d errors=%d %s" % (mb, n, errors, first), flush=True)
    return 1 if errors else 0


if len(sys.argv) > 2 and sys.argv[1] == "--vram":
    sys.exit(vram_main(int(sys.argv[2])))

SRV, RUN = sys.argv[1], sys.argv[2]
MINUTES = max(1, int(sys.argv[3]))
TESTS = [t for t in sys.argv[4].split(",") if t]
AFTER = sys.argv[5]
BOOT = int(sys.argv[6])
URL = "http://%s/api/diag/event?run=%s" % (SRV, RUN)

lock = threading.Lock()
backlog = []          # events not yet taken by the server (it was restarting): sent with the next one
seq = 0
over = False          # the verdict has been sent
at = "start"          # what is going on, in every event
peaks = {}            # highest reading per name, since the test now running began
tops = {}             # ... and of the whole run
problems = []         # (severity "fail" | "warn", text)
T0 = time.monotonic()  # durations by the steady clock: the wall clock is set while the tests run
UP0 = time.monotonic()  # the kernel's clock when the agent started: older kernel messages are start-up messages


def post(lines):
    req = urllib.request.Request(URL, data=("\n".join(lines) + "\n").encode(), method="POST")
    with urllib.request.urlopen(req, timeout=5) as r:
        return r.status


POST_MAX = 256 << 10  # one request, well under what the server takes (diag.rs EVENT_MAX)


def flush():
    """Sends the backlog (the caller holds `lock`) in pieces; each is dropped once taken. Raises on the first not."""
    while backlog:
        n, size = 1, len(backlog[0]) + 1
        while n < len(backlog) and size + len(backlog[n]) + 1 <= POST_MAX:
            size += len(backlog[n]) + 1
            n += 1
        try:
            post(backlog[:n])
        except Exception as x:
            if not (n == 1 and getattr(x, "code", 0) == 413):  # one line too large: never taken, so not kept
                raise
        del backlog[:n]


def emit(t, **kw):
    """One event, sent now (with anything the server did not take before)."""
    global seq, over
    with lock:
        if over:  # the verdict is sent: the run is closed on the server, nothing more is taken
            return
        over = t == "done"
        seq += 1
        e = {"n": seq, "ts": round(time.time(), 2), "up": round(time.monotonic(), 1), "t": t, "at": at}
        e.update(kw)
        backlog.append(json.dumps(e, separators=(",", ":"), default=str))
        del backlog[:-5000]
        try:
            flush()
        except Exception as x:  # kept, tried again with the next event
            if getattr(x, "code", 0) in (403, 404, 410):  # the run was cancelled: nothing to report to
                screen("The run was ended on the server (%s) - stopping." % x)
                leave()
                os._exit(0)


def leave():
    """Out of the tests: off, or a restart into the machine's normal boot (the run is over on the server)."""
    # Turned off from Linux a network card no longer listens for the server's wake-up unless told to.
    for d in glob.glob("/sys/class/net/*/device"):
        sh(["ethtool", "-s", d.split("/")[4], "wol", "g"], 10)
    subprocess.run(["systemctl", "poweroff" if AFTER == "off" else "reboot"])


def screen(text):
    """A line on the PC's own screen (the tests need no one in front of it)."""
    try:
        with open("/dev/tty1", "w") as f:
            f.write("\r\n[Broom diagnostics %s] %s\r\n" % (time.strftime("%H:%M:%S"), text))
    except OSError:
        pass
    print(text, flush=True)


def problem(sev, text):
    problems.append((sev, text))
    emit("problem", sev=sev, text=text)
    screen("%s: %s" % (sev.upper(), text))


def sh(cmd, timeout=60):
    """Output of a command ('' when it is not there or fails)."""
    try:
        r = subprocess.run(cmd, shell=isinstance(cmd, str), capture_output=True, text=True, timeout=timeout)
        return (r.stdout or "") + (r.stderr if r.returncode else "")
    except Exception as x:
        return "(%s)" % x


def have(tool):
    return shutil.which(tool) is not None


def read(path):
    try:
        with open(path) as f:
            return f.read().strip()
    except OSError:
        return ""


# ---------- readings, every few seconds, for as long as the run lasts ----------

def hwmon():
    out = {}
    for d in glob.glob("/sys/class/hwmon/hwmon*"):
        name = read(d + "/name") or os.path.basename(d)
        for f in glob.glob(d + "/temp*_input"):
            v = read(f)
            if v.lstrip("-").isdigit():
                label = read(f.replace("_input", "_label")) or os.path.basename(f)[:-6]
                out["%s/%s" % (name, label)] = round(int(v) / 1000, 1)
        for f in glob.glob(d + "/fan*_input"):
            v = read(f)
            if v.isdigit() and int(v) > 0:
                out["%s/%s rpm" % (name, os.path.basename(f)[:-6])] = int(v)
    return out


GPU_Q = "temperature.gpu,fan.speed,power.draw,utilization.gpu,memory.used,clocks.current.graphics"


def gpu_now():
    if not have("nvidia-smi") or not os.path.exists("/proc/driver/nvidia/version"):
        return None
    r = sh(["nvidia-smi", "--query-gpu=" + GPU_Q, "--format=csv,noheader,nounits"], 10).strip().splitlines()
    if not r or "," not in r[0]:
        return None
    v = [x.strip() for x in r[0].split(",")]
    keys = ["temp", "fan_pct", "watt", "util_pct", "mem_mb", "mhz"]
    return {k: (float(x) if re.fullmatch(r"-?[0-9.]+", x) else x) for k, x in zip(keys, v)}


def throttled():
    n = 0
    for f in glob.glob("/sys/devices/system/cpu/cpu*/thermal_throttle/*_throttle_count"):
        v = read(f)
        n += int(v) if v.isdigit() else 0
    return n


def sample():
    t = hwmon()
    cpu = [v for k, v in t.items() if k.startswith("coretemp/") and "rpm" not in k]
    m = {k: int(v.split()[0]) // 1024 for k, v in
         (l.split(":", 1) for l in read("/proc/meminfo").splitlines()[:5]) if k in ("MemTotal", "MemAvailable")}
    mhz = [float(l.split(":")[1]) for l in read("/proc/cpuinfo").splitlines() if l.startswith("cpu MHz")]
    s = {"cpu_c": max(cpu) if cpu else None, "load": read("/proc/loadavg").split()[0],
         "mhz": round(sum(mhz) / len(mhz)) if mhz else None, "mem_avail_mb": m.get("MemAvailable"),
         "throttled": throttled(), "temps": t}
    g = gpu_now()
    if g:
        s["gpu"] = g
    for k, v in (("CPU", s["cpu_c"]), ("GPU", g and g.get("temp"))):
        if isinstance(v, (int, float)):
            peaks[k] = max(v, peaks.get(k, -1))
            tops[k] = max(v, tops.get(k, -1))
    return s


def readings():
    while True:
        try:
            emit("s", **sample())
        except Exception as x:
            emit("note", text="readings: %s" % x)
        time.sleep(5)


# ---------- the kernel's own messages, as they come ----------

# Lines that report a fault - not the ones that merely name a checker ("EDAC MC: Ver", "AER: enabled").
BAD = re.compile(r"\[hardware error\]|machine check events? logged|machine check exception|"
                 r"\bedac\b.*\b(ce|ue|errors?)\b|bad mem addr|nvrm: xid|aer: .*(error|corrected|uncorrect|fatal)|"
                 r"pcie bus error|i/o error|soft lockup|hard lockup|rcu.*stall|\boops\b|\bbug:|"
                 r"general protection|temperature above threshold|critical temperature|out of memory|segfault",
                 re.I)
MILD = re.compile(r"corrected|temperature above threshold|aer:.*correct|out of memory", re.I)


def kernel_log():
    try:
        fd = os.open("/dev/kmsg", os.O_RDONLY)
    except OSError as x:
        emit("note", text="kernel log not readable: %s" % x)
        return
    while True:
        try:
            rec = os.read(fd, 8192).decode("utf-8", "replace")
        except OSError:
            continue  # a record was overwritten before it was read: go on with the next
        head, _, msg = rec.partition(";")
        msg = msg.split("\n")[0]
        f = head.split(",")
        try:
            prio, ts = int(f[0]) & 7, int(f[2]) / 1e6
        except (ValueError, IndexError):
            prio, ts = 6, UP0
        bad = BAD.search(msg)
        if prio <= 4 or bad:
            emit("k", prio=prio, msg=msg[:500], bad=bool(bad), kt=round(ts, 2))
        # Messages from before the agent started are judged once, in early_ram and boot_messages.
        if bad and ts >= UP0 and not any(msg[:60] in p[1] for p in problems):
            problem("warn" if MILD.search(msg) else "fail", "kernel: " + msg[:200])


# ---------- tests ----------

def test(name):
    """Marks a test's start and end around the function it wraps; an exception in it is a result, not a crash."""
    def wrap(f):
        def run(*a):
            global at
            at = name
            t = time.monotonic()
            emit("test", name=name, state="start")
            screen("%s ..." % name)
            try:
                ok, detail = f(*a)
            except Exception as x:
                ok, detail = None, "could not run: %s" % x
            emit("test", name=name, state="end", ok=ok, detail=detail, secs=round(time.monotonic() - t))
            screen("%s: %s%s" % (name, {True: "ok", False: "FAILED", None: "skipped"}[ok],
                                 " - " + detail if detail else ""))
            if ok is False:
                problems.append(("fail", "%s: %s" % (name, detail)))
            elif ok is None:
                problems.append(("warn", "%s not run: %s" % (name, detail)))
            return ok
        return run
    return wrap


tail = []  # the last lines of the tool `stream` ran last


def stream(name, cmd, secs, bad=None, stop=signal.SIGINT):
    """Runs a tool for at most `secs`, its output sent on line by line. Returns (exit code, lines matching `bad`)."""
    p = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, stdin=subprocess.DEVNULL, text=True,
                         bufsize=1, start_new_session=True)
    hits, last, held, end = [], 0.0, [], time.monotonic() + secs
    del tail[:]

    def watchdog():
        while p.poll() is None:
            if time.monotonic() > end:
                try:
                    os.killpg(p.pid, stop)
                    time.sleep(8)
                    os.killpg(p.pid, signal.SIGKILL)
                except OSError:
                    pass
            time.sleep(1)
    threading.Thread(target=watchdog, daemon=True).start()
    for line in p.stdout:
        line = line.rstrip()
        if not line:
            continue
        tail.append(line)
        del tail[:-40]
        if bad and bad.search(line):
            hits.append(line)
            emit("out", name=name, line=line[:400], bad=True)
            continue
        held.append(line[:400])
        if time.monotonic() - last >= 1:  # at most one message a second for a chatty tool; nothing is dropped
            emit("out", name=name, lines=held)
            held, last = [], time.monotonic()
    if held:
        emit("out", name=name, lines=held)
    return p.wait(), hits


@test("RAM at early boot")
def early_ram():
    log = sh("dmesg", 20)
    cmd = read("/proc/cmdline")
    bad = [l for l in log.splitlines() if "bad mem addr" in l]
    if bad:
        for l in bad[:20]:
            emit("out", name="early_memtest", line=l, bad=True)
        return False, "%d faulty region(s) found by the kernel before anything used the memory" % len(bad)
    m = re.search(r"early_memtest: # of tests: (\d+)", log)
    if not m:
        if "memtest" not in cmd:
            return None, "the golden does not start the kernel with memtest= (run broom-diag.sh in it again)"
        return None, "the kernel reported no early memory test"
    return True, "%s patterns over all free memory, no fault" % m.group(1)


@test("Start-up messages")
def boot_messages():
    hits = [l for l in sh("dmesg", 20).splitlines() if BAD.search(l) and "early_memtest" not in l]
    for l in hits[:40]:
        emit("out", name="dmesg", line=l[:400], bad=True)
    hard = [l for l in hits if not MILD.search(l)]
    if hard:
        return False, "%d hardware error message(s) since power-on, first: %s" % (len(hard), hard[0][-160:])
    if hits:
        problems.append(("warn", "corrected hardware errors since power-on: %s" % hits[0][-160:]))
    return True, "no hardware error reported by the kernel since power-on"


def dmi_blocks(kind):
    out = []
    for b in sh(["dmidecode", "-t", str(kind)], 20).split("\n\n"):
        d = {}
        for l in b.splitlines():
            if l.startswith("\t") and ":" in l:
                k, v = l.strip().split(":", 1)
                d[k.strip()] = v.strip()
        if d:
            out.append(d)
    return out


@test("Inventory")
def inventory():
    pick = lambda d, ks: {k: d.get(k) for k in ks if d.get(k) not in (None, "", "Not Specified", "Default string")}
    info = {}
    for kind, name, keys in ((1, "system", ["Manufacturer", "Product Name", "Serial Number", "UUID"]),
                             (2, "board", ["Manufacturer", "Product Name", "Version", "Serial Number"]),
                             (0, "bios", ["Vendor", "Version", "Release Date"])):
        b = dmi_blocks(kind)
        info[name] = pick(b[0], keys) if b else {}
    cpu = dmi_blocks(4)
    info["cpu"] = pick(cpu[0], ["Version", "Core Count", "Thread Count", "Max Speed", "Current Speed", "Voltage"]) \
        if cpu else {}
    info["cpu"]["model"] = next((l.split(":", 1)[1].strip() for l in read("/proc/cpuinfo").splitlines()
                                 if l.startswith("model name")), "")
    info["cpu"]["microcode"] = next((l.split(":", 1)[1].strip() for l in read("/proc/cpuinfo").splitlines()
                                     if l.startswith("microcode")), "")
    mods = [pick(m, ["Locator", "Size", "Type", "Speed", "Configured Memory Speed", "Manufacturer", "Part Number",
                     "Serial Number", "Configured Voltage"]) for m in dmi_blocks(17)
            if m.get("Size", "No Module Installed") != "No Module Installed"]
    info["memory"] = {"modules": mods, "total_mb": int(read("/proc/meminfo").split()[1]) // 1024}
    info["pci"] = [l for l in sh("lspci -nn", 20).splitlines()
                   if re.search(r"VGA|3D|Ethernet|Network|Audio|Non-Volatile|SATA|USB", l)]
    for l in info["pci"]:
        if re.search(r"VGA|3D", l):
            vv = sh("lspci -vv -s " + l.split()[0], 20)
            info.setdefault("gpu_link", []).append(
                {"dev": l, "can": re.findall(r"LnkCap:.*?Speed ([^,]+), Width (x\d+)", vv)[:1],
                 "now": re.findall(r"LnkSta:\s*Speed ([^,(]+)[^,]*, Width (x\d+)", vv)[:1]})
    nics = []
    for d in glob.glob("/sys/class/net/*"):
        n = os.path.basename(d)
        if n != "lo":
            nics.append({"name": n, "mac": read(d + "/address"), "speed_mbit": read(d + "/speed"),
                         "driver": os.path.basename(os.path.realpath(d + "/device/driver"))})
    info["network"] = nics
    info["usb"] = [l.split("ID ", 1)[-1] for l in sh("lsusb", 20).splitlines() if "root hub" not in l]
    info["disks"] = [l for l in sh("lsblk -dn -o NAME,MODEL,SIZE,TRAN", 20).splitlines() if "iscsi" not in l]
    sb = glob.glob("/sys/firmware/efi/efivars/SecureBoot-*")
    try:
        info["secure_boot"] = bool(open(sb[0], "rb").read()[4]) if sb else None
    except OSError:
        info["secure_boot"] = None
    info["kernel"] = os.uname().release
    emit("info", data=info)
    slots = ", ".join("%s %s" % (m.get("Locator", "?"), m.get("Size", "?")) for m in mods)
    return True, "%s, %s; RAM %d MB (%s)" % (info["board"].get("Product Name", "board ?"), info["cpu"]["model"],
                                             info["memory"]["total_mb"], slots or "modules not listed")


# stress-ng's own verdicts: a "fail:" / "error:" line, or its summary counting a failed stressor ("failed: 0" is fine).
STRESS_BAD = re.compile(r"stress-ng: (fail|error):|\bfailed: [1-9]|bit errors?|data mismatch|corrupt", re.I)


@test("RAM under load")
def ram(secs):
    if not have("stress-ng"):
        return None, "stress-ng is not in the golden"
    avail = int(next(l.split()[1] for l in read("/proc/meminfo").splitlines() if l.startswith("MemAvailable")))
    # An eighth (4 GB at least) stays free: the workers need room of their own beyond what they test, and a system
    # whose disk is on the network must never run out of memory. The kernel's early test covered all of it already.
    avail_mb = avail // 1024
    use_mb = max(256, avail_mb - max(4096, avail_mb // 8))
    n = os.cpu_count() or 1
    emit("note", text="testing %d MB of %d MB available with %d workers" % (use_mb, avail // 1024, n))
    # --vm-bytes is the total, shared between the workers (stress-ng says what each one got).
    code, hits = stream("stress-ng", ["stress-ng", "--vm", str(n), "--vm-bytes", "%dm" % use_mb,
                                      "--vm-method", "all", "--verify", "--vm-keep", "--timeout", "%ds" % secs,
                                      "--metrics-brief"], secs + 120, STRESS_BAD)
    if hits:
        return False, "%d MB tested: %s" % (use_mb, hits[0][-200:])
    if code not in (0, None):
        return False, "stress-ng ended with code %s (see its output)" % code
    return True, "%d MB written and read back with changing patterns for %d min, no error" % (use_mb, secs // 60)


@test("CPU under load")
def cpu(secs):
    if not have("stress-ng"):
        return None, "stress-ng is not in the golden"
    before = throttled()
    peaks.pop("CPU", None)
    code, hits = stream("stress-ng", ["stress-ng", "--cpu", "0", "--cpu-method", "all", "--verify", "--timeout",
                                      "%ds" % secs, "--metrics-brief"], secs + 120, STRESS_BAD)
    thr, peak = throttled() - before, peaks.get("CPU")
    if hits:
        return False, hits[0][-200:]
    if code not in (0, None):
        return False, "stress-ng ended with code %s (see its output)" % code
    if thr:
        problems.append(("warn", "the CPU slowed itself down for heat %d times under load (peak %s C)" % (thr, peak)))
    elif isinstance(peak, (int, float)) and peak >= 95:
        problems.append(("warn", "CPU peak %s C under load" % peak))
    return True, "every core computed and checked for %d min, no wrong result; peak %s C%s" % (
        secs // 60, peak if peak is not None else "?", ", slowed down for heat %d times" % thr if thr else "")


def nvidia_up():
    if os.path.exists("/proc/driver/nvidia/version"):
        return True
    sh("modprobe nvidia", 60)
    sh("modprobe nvidia_uvm", 30)
    return os.path.exists("/proc/driver/nvidia/version")


@test("Graphics card")
def gpu_info():
    cards = [l for l in sh("lspci -nn", 20).splitlines() if re.search(r"VGA|3D", l)]
    if not any("NVIDIA" in c.upper() or "10de" in c for c in cards):
        return None, "no NVIDIA card found (%s)" % ("; ".join(cards) or "no graphics card at all")
    if not nvidia_up():
        return False, "NVIDIA's driver did not load: %s" % (sh("dmesg | grep -i -E 'nvidia|nvrm' | tail -3", 10)
                                                             .strip().replace("\n", " / ")[-300:] or "no message")
    q = "name,vbios_version,serial,uuid,driver_version,memory.total,pcie.link.gen.gpucurrent,pcie.link.gen.max," \
        "pcie.link.width.current,pcie.link.width.max,temperature.gpu,fan.speed,power.limit"
    r = sh(["nvidia-smi", "--query-gpu=" + q, "--format=csv,noheader"], 30).strip().splitlines()
    if not r or "," not in r[0]:
        return False, "nvidia-smi does not see the card: %s" % " ".join(r)[:200]
    d = dict(zip(q.split(","), [x.strip() for x in r[0].split(",")]))
    emit("info", data={"gpu": d})
    detail = "%s, %s, link gen %s x%s (card can gen %s x%s), VBIOS %s, driver %s" % (
        d["name"], d["memory.total"], d["pcie.link.gen.gpucurrent"], d["pcie.link.width.current"],
        d["pcie.link.gen.max"], d["pcie.link.width.max"], d["vbios_version"], d["driver_version"])
    if d["pcie.link.width.current"] != d["pcie.link.width.max"]:
        problems.append(("warn", "graphics card runs at x%s of its x%s lanes (seating, slot or cable)" % (
            d["pcie.link.width.current"], d["pcie.link.width.max"])))
    return True, detail


MEMTEST_VULKAN = "/opt/broom-diag/memtest_vulkan"


@test("Graphics memory")
def vram(secs):
    peaks.pop("GPU", None)
    if os.path.exists(MEMTEST_VULKAN):  # the well-known tester, when someone put it into the golden
        began = time.monotonic()
        code, hits = stream("memtest_vulkan", [MEMTEST_VULKAN], secs, re.compile(r"error|fail|mismatch|lost", re.I))
        ran = time.monotonic() - began
        out_ok = [l for l in hits if re.search(r"no errors|0 errors|testing|passed", l, re.I)]
        hits = [l for l in hits if l not in out_ok]
        if hits:
            return False, hits[0][-200:]
        if ran < secs - 5:  # it tests until it is stopped: ending by itself is a crash, or it never started
            return False, "memtest_vulkan ended after %d s (code %s): %s" % (ran, code, (tail or ["no output"])[-1][-200:])
        return True, "written and checked for %d min, no error; peak %s C" % (secs // 60, peaks.get("GPU", "?"))
    if "ok" not in sh([sys.executable, "-c", "import pyopencl, numpy; print('ok')"], 60):
        return None, "python3-pyopencl is not in the golden (run broom-diag.sh in it again)"
    code, hits = stream("graphics memory", [sys.executable, "-u", "-W", "ignore", os.path.abspath(__file__), "--vram", str(secs)],
                        secs + 420, re.compile(r"VRAM-ERROR|Traceback|Error:", re.I), signal.SIGTERM)
    res = next((l for l in reversed(tail) if l.startswith("VRAM-")), "")
    m = re.match(r"VRAM-RESULT mb=(\d+) passes=(\d+) errors=(\d+) ?(.*)", res)
    if res.startswith("VRAM-NONE"):
        return None, res[10:]
    if not m:
        return False, "the test ended without a result (code %s): %s" % (code, (hits or tail or ["no output"])[-1][-200:])
    mb, passes, errors, first = int(m.group(1)), int(m.group(2)), int(m.group(3)), m.group(4)
    if errors:
        return False, "%d wrong words in %d MB over %d passes; first: %s" % (errors, mb, passes, first)
    return True, "%d MB written and read back by the card %d times (6 patterns), no error; peak %s C" % (
        mb, passes, peaks.get("GPU", "?"))


@test("Graphics under load")
def gpu_load(secs):
    if not have("vkmark"):
        return None, "vkmark is not in the golden"
    peaks.pop("GPU", None)
    per = max(10, secs // 3)
    # Drawn straight onto the PC's monitor (NVIDIA's driver offers no screenless surface), as fast as the card can.
    code, hits = stream("vkmark", ["vkmark", "--winsys", "display", "--present-mode", "immediate",
                                   "-b", "shading:shading=phong:duration=%d" % per,
                                   "-b", "effect2d:kernel=blur:duration=%d" % per,
                                   "-b", "desktop:duration=%d" % per], secs + 120,
                        re.compile(r"error|fail|device ?lost", re.I))
    fps = [m.group(1) for l in tail for m in [re.search(r"FPS: (\d+)", l)] if m]
    if hits and not fps and not re.search(r"device ?lost", " ".join(hits), re.I):
        return None, "nothing could be drawn (no monitor on the card?): %s" % hits[0][-160:]
    if hits:
        return False, hits[0][-200:]
    if code not in (0, None, -signal.SIGINT):
        return False, "vkmark ended with code %s (see its output)" % code
    if not fps:
        return None, "vkmark drew nothing (see its output)"
    peak = peaks.get("GPU")
    if isinstance(peak, (int, float)) and peak >= 87:
        problems.append(("warn", "graphics card peak %s C under load" % peak))
    return True, "three scenes drawn on the monitor for %d min without an error (%s frames a second); peak %s C" % (
        secs // 60, " / ".join(fps), peak if peak is not None else "?")


# ---------- the network between this PC and the server ----------
# The PC's card, its cable and the switch port, at the speed they agreed on and with this system's own driver (a fault
# only another system's driver has is not seen here). Echo requests to the server every 10 ms - on a quiet line, then
# while this system's disk (the server's, over the same cable) is read and written as fast as it goes. A healthy line
# answers every one; a line that goes deaf for a moment loses a row of them, which is what stops a network boot.

GAP = 0.01           # seconds between echo requests
BURST = 5            # this many lost in a row (50 ms with no answer) is a break in the line, not chance
CHUNK = 1 << 20      # the disk is read and written in pieces of this size, past the page cache
NET_STATS = ("rx_errors", "rx_crc_errors", "rx_missed_errors", "rx_length_errors", "rx_frame_errors", "rx_dropped",
             "tx_errors", "tx_dropped")


def net_dev():
    """(the interface the server is reached through, the server's address); the interface is None when unknown."""
    host = SRV.rsplit(":", 1)[0] if SRV.count(":") == 1 else SRV
    try:
        addr = socket.gethostbyname(host)
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as s:
            s.connect((addr, 9))                     # no packet is sent: the kernel only picks the route
            mine = s.getsockname()[0]
    except OSError:
        return None, host
    import fcntl
    for _, name in socket.if_nameindex():
        try:
            with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as s:
                a = fcntl.ioctl(s.fileno(), 0x8915, struct.pack("256s", name.encode()[:15]))[20:24]   # SIOCGIFADDR
            if socket.inet_ntoa(a) == mine:
                return name, addr
        except OSError:
            pass
    return None, addr


def link_modes(text):
    """ethtool's lists of link modes as speeds in Mb/s: {"supported": [...], "advertised": [...], "partner": [...]}."""
    names = {"supported link modes": "supported", "advertised link modes": "advertised",
             "link partner advertised link modes": "partner"}
    out, key = {}, None
    for l in text.splitlines():
        if ":" in l:
            k, l = l.split(":", 1)
            key = names.get(k.strip().lower())
        if key:
            out.setdefault(key, []).extend(int(x) for x in re.findall(r"(\d+)base", l))
    return {k: sorted(set(v)) for k, v in out.items()}


def nic_counts(dev):
    d = "/sys/class/net/%s/" % dev
    c = {k: int(read(d + "statistics/" + k) or 0) for k in NET_STATS}
    c["link_drops"] = int(read(d + "carrier_down_count") or 0)
    return c


def tcp_counts():
    out = {}
    for f in ("/proc/net/snmp", "/proc/net/netstat"):
        ls = read(f).splitlines()
        for h, v in zip(ls[::2], ls[1::2]):
            for k, x in zip(h.split()[1:], v.split()[1:]):
                if x.lstrip("-").isdigit():
                    out[k] = int(x)
    return {k: out.get(k, 0) for k in ("OutSegs", "RetransSegs", "TCPOFOQueue", "TCPTimeouts")}


def csum(b):
    if len(b) % 2:
        b += b"\0"
    s = sum(struct.unpack("!%dH" % (len(b) // 2), b))
    s = (s >> 16) + (s & 0xFFFF)
    s += s >> 16
    return ~s & 0xFFFF


def tally(sent, back):
    """What came back of `sent` numbered echo requests (`back`: number -> seconds it took)."""
    runs = []   # [first number, how many] of each row of lost ones
    for i in range(sent):
        if i not in back:
            if runs and runs[-1][0] + runs[-1][1] == i:
                runs[-1][1] += 1
            else:
                runs.append([i, 1])
    rt = sorted(back.values())
    return {"sent": sent, "lost": sum(r[1] for r in runs), "longest": max((r[1] for r in runs), default=0),
            "breaks": [r for r in runs if r[1] >= BURST],
            "ms": round(rt[len(rt) // 2] * 1000, 2) if rt else None, "ms_max": round(rt[-1] * 1000, 1) if rt else None}


def pings(addr, secs):
    """Echo requests to `addr` every GAP for `secs`, each numbered in its data: the tally of the answers.
    A socket of our own (the agent runs as root): no tool to depend on, and no answer taken for another's."""
    s = socket.socket(socket.AF_INET, socket.SOCK_RAW, socket.IPPROTO_ICMP)
    s.settimeout(0.2)
    me, tag = os.getpid() & 0xFFFF, os.urandom(4)   # the tag: a late answer to an earlier round is not this round's
    sent, back, done = [], {}, threading.Event()

    def listen():
        while not done.is_set():
            try:
                d, who = s.recvfrom(2048)
            except socket.timeout:
                continue
            except OSError:
                return
            now = time.monotonic()
            h = (d[0] & 15) * 4
            if who[0] != addr or len(d) < h + 20 or d[h] != 0 or d[h + 4:h + 6] != struct.pack("!H", me) \
                    or d[h + 8:h + 12] != tag:
                continue
            n = struct.unpack("!Q", d[h + 12:h + 20])[0]
            if n < len(sent):
                back.setdefault(n, now - sent[n])
    t = threading.Thread(target=listen, daemon=True)
    t.start()
    nxt = time.monotonic()
    end = nxt + secs
    while nxt < end:
        n = len(sent)
        body = tag + struct.pack("!Q", n) + b"\0" * 44
        head = struct.pack("!BBHHH", 8, 0, 0, me, n & 0xFFFF)
        sent.append(time.monotonic())
        try:
            s.sendto(struct.pack("!BBHHH", 8, 0, csum(head + body), me, n & 0xFFFF) + body, (addr, 0))
        except OSError:
            pass   # no link, no route: a lost one
        nxt += GAP
        d = nxt - time.monotonic()
        if d > 0:
            time.sleep(d)
        else:
            nxt = time.monotonic()   # this machine was busy: no catching up in a burst
    time.sleep(1)   # the last answers
    done.set()
    t.join(2)
    s.close()
    return tally(len(sent), back)


def root_disk():
    """The disk this system runs from when it is the server's (over the network): its device, else None."""
    src = sh(["findmnt", "-n", "-o", "SOURCE", "/"], 10).strip().split("[")[0]
    if not src.startswith("/dev/"):
        return None
    # The root may sit on a partition, or on a volume on one: what it stands on, down to the disk itself.
    for l in sh(["lsblk", "-n", "-s", "-l", "-o", "NAME,TYPE,TRAN", src], 10).splitlines():
        f = l.split()
        if len(f) >= 2 and f[1] == "disk":
            dev = "/dev/" + f[0]
            return dev if os.path.exists(dev) and ("iscsi" in f[2:] or f[0].startswith("nbd")) else None
    return None


def cable_test(dev):
    """The card's own look at its cable, where its driver has one: ([(pair, finding, metres to the fault or None)], None);
    (None, why) when this card has none. The link drops for the seconds it takes."""
    try:
        r = subprocess.run(["ethtool", "--cable-test", dev], capture_output=True, text=True, timeout=90)
    except Exception as x:
        return None, str(x)[:120]
    out = (r.stdout or "") + (r.stderr or "")
    pairs = re.findall(r"Pair (\w) code (.+)", out)
    if r.returncode or not pairs:
        return None, (out.strip().splitlines() or ["no answer"])[-1][:120]
    far = dict(re.findall(r"Pair (\w), fault length: ([\d.]+)m", out))
    for _ in range(120):   # the link is back, and the disk with it, before anything else is done
        if read("/sys/class/net/%s/carrier" % dev) == "1":
            break
        time.sleep(0.5)
    time.sleep(3)
    return [(p, c.strip(), float(far[p]) if p in far else None) for p, c in pairs], None


def signal_quality(dev):
    """What the card measures of the signal on each pair, where its driver and ethtool report it: lines, else []."""
    try:
        r = subprocess.run(["ethtool", "--show-mse", dev], capture_output=True, text=True, timeout=20)
    except Exception:
        return []
    return [l.strip() for l in r.stdout.splitlines() if l.strip()][:20] if r.returncode == 0 else []


class Load:
    """Threads that move data between this PC and the server's disk until told to stop."""

    def __init__(self, work, n, *args):
        self.stop, self.moved, self.err = threading.Event(), [0] * n, []
        self.th = [threading.Thread(target=self.run, args=(work, i) + args, daemon=True) for i in range(n)]
        self.t = time.monotonic()
        for t in self.th:
            t.start()

    def run(self, work, i, *args):
        try:
            work(self, i, *args)
        except Exception as x:
            self.err.append(str(x))

    def end(self):
        """MB a second it reached."""
        self.stop.set()
        for t in self.th:
            t.join(60)
        return sum(self.moved) / (1 << 20) / max(0.001, time.monotonic() - self.t)


def read_disk(load, i, dev, parts):
    buf = mmap.mmap(-1, CHUNK)   # page-aligned, as reading past the cache needs
    fd = os.open(dev, os.O_RDONLY | os.O_DIRECT)
    try:
        size = os.lseek(fd, 0, os.SEEK_END) // CHUNK * CHUNK
        pos = size * i // parts // CHUNK * CHUNK   # each reader in its own part of the disk
        while not load.stop.is_set():
            n = os.preadv(fd, [buf], pos)
            load.moved[i] += max(n, 0)
            pos = pos + CHUNK if n == CHUNK and pos + 2 * CHUNK <= size else 0
    finally:
        os.close(fd)


def write_disk(load, i, path, size):
    buf = mmap.mmap(-1, CHUNK)
    buf.write(os.urandom(CHUNK))
    fd = os.open("%s.%d" % (path, i), os.O_WRONLY | os.O_CREAT | os.O_DIRECT, 0o600)
    try:
        pos = 0
        while not load.stop.is_set():   # the same room over and over: the server keeps one copy of it
            load.moved[i] += os.pwritev(fd, [buf], pos)
            pos = (pos + CHUNK) % size
        os.fsync(fd)
    finally:
        os.close(fd)
        try:
            os.unlink("%s.%d" % (path, i))
        except OSError:
            pass


@test("Network link")
def net_link():
    dev, addr = net_dev()
    if not dev:
        return None, "the network card the server (%s) is reached through was not found" % addr
    d = "/sys/class/net/%s/" % dev
    speed, duplex = read(d + "speed"), read(d + "duplex")
    speed = int(speed) if speed.isdigit() else 0
    modes = link_modes(sh(["ethtool", dev], 15))
    drv = sh(["ethtool", "-i", dev], 15)
    fw = re.search(r"firmware-version:\s*(\S.*)", drv)
    card, far = max(modes.get("supported") or [0]), max(modes.get("partner") or [0])
    pairs, why = cable_test(dev) if have("ethtool") else (None, "ethtool is not in the golden")
    signal = signal_quality(dev)
    emit("info", data={"link": {"card": dev, "driver": os.path.basename(os.path.realpath(d + "device/driver")),
                                "firmware": fw.group(1).strip() if fw else None, "speed_mbit": speed or None,
                                "duplex": duplex, "card_offers": modes.get("supported"),
                                "other_end_offers": modes.get("partner"), "server": addr,
                                "cable_test": ", ".join("pair %s %s%s" % (p, c, " at %g m" % m if m is not None else "")
                                                        for p, c, m in pairs) if pairs else "none by this card (%s)" % why,
                                "signal": signal or None}})
    if signal:
        emit("out", name="network", lines=["signal on the pairs, as the card measures it:"] + signal)
    odd = [(p, c, m) for p, c, m in pairs or [] if c.upper() != "OK"]
    if odd:
        problems.append(("warn", "the network card's own cable test: " + ", ".join(
            "pair %s %s%s" % (p, c.lower(), " about %g m away" % m if m is not None else "") for p, c, m in odd)))
    if not speed:
        return None, "%s reports no link speed (%s)" % (dev, "ethtool is not in the golden" if not have("ethtool")
                                                         else "driver without it")
    detail = "%s: %d Mb/s, %s duplex; the card offers up to %s Mb/s, the other end %s" % (
        dev, speed, duplex or "?", card or "?", "up to %d Mb/s" % far if far else "did not say")
    if duplex == "half":
        return False, detail + " - half duplex: the two ends did not agree (cable, plug or port)"
    if speed < 1000 <= card:
        return False, detail + " - this slow means the cable or a plug carries only some of its wires"
    if far and speed < min(card, far):
        problems.append(("warn", "the network link runs at %d Mb/s although both ends offer %d: they fell back "
                                 "(cable quality, plugs)" % (speed, min(card, far))))
    return True, detail


def said(what, p, rate=None):
    lost = "none lost" if not p["lost"] else "%d lost (%.2f %%), at most %d in a row" % (
        p["lost"], 100.0 * p["lost"] / max(1, p["sent"]), p["longest"])
    line = "%s%s: %d echo requests, %s; answers took %s ms, the slowest %s ms" % (
        what, " at %d MB/s" % rate if rate is not None else "", p["sent"], lost, p["ms"], p["ms_max"])
    emit("out", name="network", lines=[line])
    for first, n in p["breaks"][:10]:
        emit("out", name="network", bad=True, line="%s: no answer for %d ms (%d echo requests in a row), %.1f s in" % (
            what, n * GAP * 1000, n, first * GAP))
    return line.split(";")[0]


@test("Network to the server")
def net(secs):
    dev, addr = net_dev()
    if not dev:
        return None, "the network card the server (%s) is reached through was not found" % addr
    try:
        socket.socket(socket.AF_INET, socket.SOCK_RAW, socket.IPPROTO_ICMP).close()
    except OSError as x:
        return None, "echo requests cannot be sent from here: %s" % x
    secs = min(secs, 300)   # reading and writing at full speed is the server's load too: a few minutes at most
    quiet = max(10, secs // 5)
    busy = max(10, (secs - quiet) // 2)
    speed = read("/sys/class/net/%s/speed" % dev)
    speed = int(speed) if speed.isdigit() else 0
    n0 = nic_counts(dev)
    rounds, told, notes = [], [], []
    p = pings(addr, quiet)
    rounds.append(("quiet line", p, False))
    told.append(said("quiet line", p))
    disk = root_disk()
    if not disk:
        notes.append("not tested under load: this system's disk is not the server's")
    else:
        load = Load(read_disk, 4, disk, 4)
        p = pings(addr, busy)
        rate = load.end()
        if load.err and not sum(load.moved):
            notes.append("reading the disk failed: %s" % load.err[0][:120])
        rounds.append(("reading", p, True))
        told.append(said("reading", p, rate))
        if speed and rate * 8 < speed * 0.05 and not load.err:
            problems.append(("warn", "reading from the server reached only %d MB/s over a %d Mb/s link (a busy "
                                     "server, or the line)" % (rate, speed)))
        free = os.statvfs("/var/tmp")
        free = free.f_bavail * free.f_frsize
        size = (512 << 20) if free >= (3 << 30) else (128 << 20) if free >= (1 << 30) else 0
        if not size:
            notes.append("writing not tested: under 1 GB free on this system's disk")
        else:
            t0 = tcp_counts()
            load = Load(write_disk, 2, "/var/tmp/broom-diag-net", size)
            p = pings(addr, busy)
            rate = load.end()
            t1 = tcp_counts()
            if load.err and not sum(load.moved):
                notes.append("writing not tested: %s" % load.err[0][:120])
            else:
                rounds.append(("writing", p, True))
                told.append(said("writing", p, rate))
                out, again = t1["OutSegs"] - t0["OutSegs"], t1["RetransSegs"] - t0["RetransSegs"]
                emit("out", name="network", lines=["writing: %d of %d TCP segments had to be sent again" % (again, out)])
                if out > 1000 and again * 100 > out:
                    problems.append(("warn", "while writing, %.1f %% of what this PC sent had to be sent again" % (
                        100.0 * again / out)))
    n1 = nic_counts(dev)
    grew = {k: n1[k] - n0[k] for k in n1 if n1[k] > n0[k]}
    emit("info", data={"net": {"rounds": [dict(p, name=w) for w, p, _ in rounds], "counters": grew, "notes": notes}})
    bad = []
    if grew.get("link_drops"):
        bad.append("the link went down %d time(s) during the test" % grew["link_drops"])
    breaks = [(w, n) for w, p, _ in rounds for _, n in p["breaks"]]
    if breaks:
        bad.append("the line went deaf %d time(s), for up to %d ms (%d echo requests in a row unanswered; first while: "
                   "%s)" % (len(breaks), max(n for _, n in breaks) * GAP * 1000, max(n for _, n in breaks), breaks[0][0]))
    for w, p, loaded in rounds:
        pct = 100.0 * p["lost"] / max(1, p["sent"])
        if p["breaks"]:
            continue
        if not loaded and pct > 1:
            bad.append("%.1f %% of the echo requests lost on a quiet line" % pct)
        elif (not loaded and p["lost"]) or pct >= 0.5:
            problems.append(("warn", "network, %s: %d of %d echo requests lost" % (w, p["lost"], p["sent"])))
    # Damaged on the line: what the card could not read. Frames it had no room for while this PC was busy ("missed",
    # "dropped") are this PC not keeping up, not the line - told, not held against it.
    errs = sum(grew.get(k, 0) for k in ("rx_crc_errors", "rx_length_errors", "rx_frame_errors", "tx_errors"))
    if errs:
        problems.append(("warn", "the network card counted %d damaged frames during the test (%s)" % (
            errs, ", ".join("%s %d" % kv for kv in sorted(grew.items()) if kv[0] != "link_drops"))))
    late = grew.get("rx_missed_errors", 0)
    detail = "; ".join(told + notes)
    if bad:
        return False, "; ".join(bad) + " - " + detail
    return True, detail + "; link never dropped" + ("" if errs else ", no damaged frame") + (
        " (%d frames arrived faster than this PC took them)" % late if late else "")


def set_clock():
    """The server's time, once, and no time service after it: a PC whose clock chip keeps local time (Windows does
    that) starts hours off, and the correction would land in the middle of a test."""
    sh("timedatectl set-ntp false", 20)
    try:
        import email.utils
        with urllib.request.urlopen("http://%s/broom-diag.sh" % SRV, timeout=5) as r:
            now = email.utils.parsedate_to_datetime(r.headers["Date"]).timestamp()
        off = now - time.time()
        if abs(off) > 2:
            time.clock_settime(time.CLOCK_REALTIME, now)
        return round(off)
    except Exception as x:
        return "not set: %s" % x


def stay_in_memory():
    """The agent's own pages are never given up for a test's: it goes on reporting when memory is tight."""
    try:
        import ctypes
        ctypes.CDLL(None, use_errno=True).mlockall(3)  # MCL_CURRENT | MCL_FUTURE
    except Exception:
        pass


def main():
    global at
    stay_in_memory()
    clock = set_clock()
    emit("start", clock_was_off_s=clock, boot=BOOT, minutes=MINUTES, tests=TESTS, after=AFTER, kernel=os.uname().release,
         cmdline=read("/proc/cmdline"), agent=1)
    screen("run %s: %s, %d min of load. Results go to the server as they come." % (RUN[:8], ", ".join(TESTS), MINUTES))
    if BOOT > 1:
        problem("fail", "the PC restarted by itself during the tests (this is start %d)" % BOOT)
    for m in ("coretemp", "nct6775", "nct6683", "it87", "drivetemp"):
        sh("modprobe " + m, 20)
    threading.Thread(target=kernel_log, daemon=True).start()
    threading.Thread(target=readings, daemon=True).start()
    early_ram()
    boot_messages()
    inventory()
    if "net" in TESTS:
        net_link()
    has_gpu = "gpu" in TESTS and gpu_info()
    load = [t for t in TESTS if t != "gpu" or has_gpu]
    # The minutes are shared: memory gets the most, then the graphics card (its memory, then drawing), then the CPU;
    # the network a short part, first - a bad line is known before the long tests, which report over it.
    weight = {"ram": 4, "gpu": 4, "cpu": 2, "net": 1}
    total = sum(weight[t] for t in load) or 1
    secs = {t: max(60, MINUTES * 60 * weight[t] // total) for t in load}
    if "net" in load:
        net(secs["net"])
    if "ram" in load:
        ram(secs["ram"])
    if "cpu" in load:
        cpu(secs["cpu"])
    if "gpu" in load:
        vram(secs["gpu"] // 2)
        gpu_load(secs["gpu"] // 2)
    at = "end"
    fails = [t for s, t in problems if s == "fail"]
    warns = [t for s, t in problems if s == "warn"]
    result = "fail" if fails else "warn" if warns else "pass"
    peak = ", ".join("%s peak %s C" % kv for kv in sorted(tops.items()))
    summary = "; ".join((fails or warns)[:4]) or "every test passed" + (" (%s)" % peak if peak else "")
    emit("done", result=result, summary=summary[:400], problems=problems, peaks=tops,
         minutes=round((time.monotonic() - T0) / 60, 1))
    screen("RESULT: %s - %s" % (result.upper(), summary))
    for _ in range(40):  # the verdict (and anything before it) not taken yet: the server is away, try on
        with lock:
            if not backlog:
                break
            try:
                flush()
            except Exception as x:
                if getattr(x, "code", 0) in (403, 404, 410):
                    break
        time.sleep(3)
    time.sleep(3)
    leave()


if __name__ == "__main__":
    try:
        main()
    except Exception as x:  # the agent's own fault is a result too
        emit("done", result="warn", summary="the agent stopped: %s" % x, problems=problems)
        raise
