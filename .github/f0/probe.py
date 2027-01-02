import glob, json, os, socket, struct, subprocess as sp, sys, tempfile, time
from pathlib import Path

os.environ.update(XDG_RUNTIME_DIR=tempfile.mkdtemp(), WGPU_BACKEND="vulkan",
                  VK_ICD_FILENAMES=glob.glob("/usr/share/vulkan/icd.d/lvp*.json")[0])
print("lavapipe", os.environ["VK_ICD_FILENAMES"])
app = Path(sys.argv[2]).resolve() if len(sys.argv) > 2 else Path.cwd() / "AppDir"
config = tempfile.mkdtemp()
if sys.argv[1] == "smoke":
    os.environ.update(APPDIR=str(app), LD_LIBRARY_PATH=str(app/"gui"))
    bad = []
    for f in app.glob("*/*"):
        if f.is_file() and f.open("rb").read(4) == b"\x7fELF":
            print(f, flush=True)
            if sp.call(["/lib64/ld-linux-x86-64.so.2", "--list", f]):
                bad.append(f.name)
    print("F0-3 unresolved", bad, "help exit", sp.call([app/"bin/evorch", "--help"]))
    gui = sp.Popen([app/"AppRun", "--config-dir", config])
    time.sleep(20)
    print("F0-3 GUI after 20s", gui.poll() if gui.poll() is not None else "alive")
    alive = gui.poll() is None
    gui.terminate()
    gui.wait(timeout=10)
    # A blank GUI need not open a browser. Send the v3 Hello on a separate control socket.
    a,b = socket.socketpair()
    c,d = socket.socketpair()
    p = sp.Popen([app/"gui/evorch-renderer", "--cache-dir", tempfile.mkdtemp()], stdin=b, stdout=d)
    b.close()
    d.close()
    a.settimeout(30)
    msg = b'{"generation":1,"id":1,"request":{"type":"hello","protocol":3}}'
    a.sendall(struct.pack("<4sHBBII", b"ERIP",3,1,0,len(msg),0)+msg)
    stream = a.makefile("rb")
    data = stream.read(16)
    if not data:
        sys.exit(f"F0-3 renderer closed before Hello: exit {p.wait(timeout=10)}")
    header = struct.unpack("<4sHBBII", data)
    reply = json.loads(stream.read(header[4]))
    print("F0-3 renderer", reply)
    stream.close()
    a.close()
    p.wait(timeout=10)
    sys.exit(not (alive and not bad and reply["outcome"]["reply"]["type"] == "hello"))

image = Path.cwd()/"evorch.AppImage"
gui = sp.Popen([image, "--config-dir", config])
time.sleep(10)
proc = Path("/proc")
def link(f):
    try: return os.readlink(f)
    except OSError: return ""

def pipes(pid):
    return {link(f): f.name for f in (proc/str(pid)/"fd").glob("*") if link(f).startswith("pipe:")}

def pidof(exe):
    return next((f.parent.name for f in proc.glob("[0-9]*/exe") if link(f)==str(exe)), None)

mount = Path(link(proc/str(gui.pid)/"fd/1023"))
def mounted():
    return any(row.split()[1] == str(mount) and row.split()[2].startswith("fuse") for row in open("/proc/mounts"))

if not mounted():
    print("F0-6 FUSE FAIL; F0-5 and F0-7 unavailable", mount, gui.poll())
    sys.exit(1)
print("F0-6 FUSE PASS", mount)
rc = sp.call(["timeout", "75", sys.executable, "-u", __file__, "smoke", mount])
print("F0-3 VM mounted", "PASS" if not rc and gui.poll() is None else "FAIL")
worker = mount/"bin/evorch-js-worker"
payload = '{"type":"run","code":"return 6 * 7;","timeout_ms":5000,"memory_limit_bytes":67108864,"tools":[]}\n'
for cmd in [[worker], ["bwrap","--ro-bind","/","/","--tmpfs","/run","--ro-bind",worker,"/run/worker","/run/worker"]]:
    r = sp.run(cmd, input=payload, text=True, stdout=sp.PIPE, timeout=12)
    ok = not r.returncode and '"type":"done"' in r.stdout and '"value":42' in r.stdout
    print("F0-7 worker protocol", cmd[0], "PASS" if ok else "FAIL", r.stdout)
daemon = pidof(image)
keep = pipes(gui.pid).keys() & pipes(daemon).keys()
core = pidof(mount/"bin/evorch-core")
print("F0-5 GUI", gui.pid, "runtime", daemon, "shared pipes", keep, "core", core)
gui.terminate()
gui.wait(timeout=10)
start = time.monotonic()
fds = pipes(core)
held = bool(keep & fds.keys())
print("F0-5 after GUI exit core pipe:fd", fds, "held", held)
def live():
    return bool(link(proc/str(core)/"exe"))
stayed = live()
while live() and time.monotonic()-start < 75:
    stayed &= mounted()
    time.sleep(.1)
end = time.monotonic()
while mounted() and time.monotonic()-end < 10:
    time.sleep(.05)
delay = time.monotonic()-end
ok = held and stayed and not live() and not mounted() and delay <= 10
print("F0-5", "PASS" if ok else "FAIL", "stayed", stayed, "core lifetime after GUI", end-start,
      "still live", live(), "unmount delay", delay, "still mounted", mounted())
