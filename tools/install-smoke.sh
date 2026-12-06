#!/bin/sh
# Smoke test of an installed swarmy, for clean installs (.github/workflows/install-check.yml):
# version, doctor on an empty home, man page, completions, and the demo dashboard drawn in a
# pseudo-terminal for a few seconds. Nothing of the machine's own is read: an empty HOME,
# SWARMY_ISOLATED, data and config in a temporary dir.
#
#   tools/install-smoke.sh [path/to/swarmy]
set -eu
B=${1:-swarmy}
echo "== $(command -v "$B" || echo "$B")"
"$B" --version
H=$(mktemp -d)
export HOME="$H" SWARMY_ISOLATED=1 SWARMY_DATA_DIR="$H/data" SWARMY_CONFIG_DIR="$H/cfg"
"$B" doctor >"$H/doctor.txt" 2>&1 || { cat "$H/doctor.txt"; echo "SMOKE_FAIL doctor"; exit 1; }
"$B" completions bash >/dev/null
"$B" man >/dev/null
# The demo in a pseudo-terminal: through python's pty where there is python (macOS: BSD script
# wants a real terminal), else through util-linux script (slim Linux images have no python).
if command -v python3 >/dev/null 2>&1; then
    python3 - "$B" "$H/demo.out" <<'PY' || { echo "SMOKE_FAIL demo"; exit 1; }
import fcntl, os, select, struct, subprocess, sys, termios, time
binary, out = sys.argv[1], sys.argv[2]
master, slave = os.openpty()
fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 50, 160, 0, 0))
p = subprocess.Popen([binary, "demo", "--no-boot"], stdin=slave, stdout=slave, stderr=slave,
                     env=dict(os.environ, TERM="xterm-256color"), start_new_session=True)
os.close(slave)
buf, t0, first = b"", time.time(), None
while time.time() - t0 < 25:
    if select.select([master], [], [], 0.1)[0]:
        try:
            buf += os.read(master, 1 << 16)
        except OSError:
            break
    if first is None and b"SWARM" in buf:
        first = time.time() - t0
    if first is not None and time.time() - t0 > first + 2 or p.poll() is not None:
        break
alive = p.poll() is None
p.terminate()
try:
    p.wait(5)
except subprocess.TimeoutExpired:
    p.kill()
open(out, "wb").write(buf)
if first is None or not alive:
    print("demo: " + ("ended" if not alive else "drew nothing") + "; its last output:")
    print(buf[-1500:].decode("utf-8", "replace"))
    sys.exit(1)
print(f"demo: first frame after ~{first:.1f} s, still running 2 s later")
PY
    echo SMOKE_OK
    exit 0
fi
command -v script >/dev/null 2>&1 || { echo "demo: skipped (no python3 or script here)"; echo SMOKE_OK; exit 0; }
cmd="stty cols 160 rows 50; exec \"$B\" demo --no-boot"
# script's input stays open (an input that ends would end the demo, as ^D would): a sleep feeds
# it through a fifo, its own job, so each can be stopped and waited for on its own.
mkfifo "$H/in"
sleep 60 >"$H/in" 2>/dev/null &
feed=$!
TERM=xterm-256color script -qec "$cmd" "$H/demo.out" <"$H/in" >/dev/null 2>&1 &
pid=$!
# Killing script closes the terminal, which ends the demo (SIGHUP).
stop() {
    kill "$pid" "$feed" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
    wait "$feed" 2>/dev/null || true
}
# The first frame comes once the made-up world is built; then the dashboard must keep running.
i=0
until grep -q "SWARM" "$H/demo.out" 2>/dev/null; do
    if ! kill -0 "$pid" 2>/dev/null; then
        stop; echo "demo ended before drawing"; tail -c 1500 "$H/demo.out" 2>/dev/null || true
        echo "SMOKE_FAIL demo"; exit 1
    fi
    i=$((i + 1))
    [ "$i" -le 200 ] || { stop; echo "demo drew nothing in 20 s"; echo "SMOKE_FAIL demo"; exit 1; }
    sleep 0.1
done
first=$i
sleep 2
kill -0 "$pid" 2>/dev/null || { stop; echo "demo ended after its first frame"; tail -c 1500 "$H/demo.out"; echo "SMOKE_FAIL demo"; exit 1; }
stop
echo "demo: first frame after ~$((first / 10)).$((first % 10)) s, still running 2 s later"
echo SMOKE_OK
