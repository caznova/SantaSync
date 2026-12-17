#!/usr/bin/env python3
"""Bounded stock vs --batch-small import/restore A/B on the CazNas DEV host, loopback only.

Both binaries are uploaded to a private 0700 /dev/shm directory and digest-checked there.
Each arm gets a fresh server (default flags plus --audit-json for request counts), store,
token, password and client state. Server bound to 127.0.0.1:0 only. Only the server PID
this script started is signalled. The run directory is removed and verified in `finally`.
Usage: SSYNC_AB_HOST=user@host SSYNC_AB_KEY=keyfile run.py <ssync> <ssync-server> <files> <rounds> <out.json>
"""
import hashlib, json, os, secrets, subprocess, sys

HOST = os.environ["SSYNC_AB_HOST"]  # user@host of the DEV NAS; not recorded here
SSH = ["ssh", "-4", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "-o", "LogLevel=ERROR",
       "-o", "ClearAllForwardings=yes", "-o", "ForwardAgent=no",
       "-i", os.environ["SSYNC_AB_KEY"], HOST]
MIN_SHM_FREE = 1 << 30
MAX_LOAD1 = 6.0
SEED = "ssync-batch-small-ab-v1"

cli_path, srv_path, files, rounds, out_path = sys.argv[1], sys.argv[2], int(sys.argv[3]), int(sys.argv[4]), sys.argv[5]
assert 1 <= files <= 20000 and 1 <= rounds <= 3, "bounded proof only"
cli, srv = open(cli_path, "rb").read(), open(srv_path, "rb").read()
sha = lambda b: hashlib.sha256(b).hexdigest()
R = "/dev/shm/ssync-batchab-" + secrets.token_hex(12)
report = {"client_sha256": sha(cli), "client_bytes": len(cli), "server_sha256": sha(srv),
          "server_bytes": len(srv), "files": files, "rounds": rounds, "seed": SEED, "arms": []}


def ssh(cmd, inp=None, t=300):
    p = subprocess.run(SSH + [cmd], input=inp, capture_output=True, timeout=t)
    return p.returncode, p.stdout.decode(errors="replace").strip(), p.stderr.decode(errors="replace").strip()


def kv(text):
    d = {}
    for line in text.splitlines():
        if "=" in line and not line.startswith(" "):
            k, v = line.split("=", 1)
            d[k.strip()] = v.strip()
    return d


FIXTURE = f'''python3 - <<'P'
import hashlib,os
n={files}; total=0
for i in range(n):
    h=hashlib.sha256(("{SEED}/%d"%i).encode()).digest()
    size=1+int.from_bytes(h[:4],"big")%4096
    d="fx/d%02d"%(i%50); os.makedirs(d,exist_ok=True)
    buf=b"";c=0
    while len(buf)<size:
        buf+=hashlib.sha256(h+c.to_bytes(4,"big")).digest(); c+=1
    open(d+"/f%06d.bin"%i,"wb").write(buf[:size]); total+=size
print("fixture_files=%d"%n); print("fixture_bytes=%d"%total)
P
(cd fx; find . -type f | sort | xargs sha256sum | sha256sum | cut -c1-64) | sed 's/^/fixture_manifest=/'
'''


def arm_script(arm, flag):
    return f'''set -u; cd {R}; rm -rf a; mkdir -m 700 a; cd a; mkdir data
head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \\n' > token; echo >> token; chmod 600 token
export SSYNC_PASSWORD=$(head -c 36 /dev/urandom | base64 | tr -d '\\n')
../ssync-server --data-dir data --listen 127.0.0.1:0 --tokens-file token --audit-json > srv.out 2> audit.log &
SP=$!
for i in $(seq 100); do grep -q "listening on" srv.out && break; sleep 0.1; done
PORT=$(sed -n 's/.*listening on 127.0.0.1:\\([0-9]*\\).*/\\1/p' srv.out | head -1)
echo port_ok=$([ -n "$PORT" ] && echo 1 || echo 0)
U=http://127.0.0.1:$PORT
echo health_caps=$(curl -s $U/v1/health | python3 -c 'import json,sys;print(",".join(json.load(sys.stdin)["capabilities"]))')
step(){{ n=$1; shift; s=$(date +%s.%N); timeout 600 "$@" </dev/null >out.$n 2>err.$n; e=$?; f=$(date +%s.%N)
  echo step_$n=$e; echo secs_$n=$(python3 -c "print(round($f-$s,3))"); }}
step init ../ssync --state stw init --server $U --token-file token --device-name ab-w
python3 - <<'P'
import json,collections
c=collections.Counter()
for l in open("audit.log"):
    try: e=json.loads(l)
    except Exception: continue
    if e.get("event")=="request_end": c[(e["route"],e.get("status"))]+=1
print("pre_import_requests="+json.dumps({{"%s:%s"%k:v for k,v in sorted(c.items())}}))
P
: > audit.mark; wc -l < audit.log > audit.pre
step import ../ssync --state stw import ../fx --to / --jobs 8 --no-thumbs {flag}
sleep 0.3; wc -l < audit.log > audit.post
step join ../ssync --state str join --server $U --token-file token --device-name ab-r
wc -l < audit.log > audit.prget
step get ../ssync --state str get / rs --jobs 8
sleep 0.3
python3 - <<'P'
import json,collections
L=open("audit.log").read().splitlines()
pre,post,prg=[int(open(f).read()) for f in ("audit.pre","audit.post","audit.prget")]
def count(lines):
    c=collections.Counter()
    for l in lines:
        try: e=json.loads(l)
        except Exception: continue
        if e.get("event")=="request_end": c["%s:%s"%(e["route"],e.get("status"))]+=1
    return dict(sorted(c.items()))
print("import_requests="+json.dumps(count(L[pre:post])))
print("restore_requests="+json.dumps(count(L[prg:])))
P
echo import_stdout=$(tail -1 out.import | tr -d '\\n')
echo import_stderr_tail=$(grep -v '^progress' err.import | tail -2 | tr '\\n' ' ' | cut -c1-300)
echo get_stderr_tail=$(grep -v '^progress' err.get | tail -2 | tr '\\n' ' ' | cut -c1-300)
echo restored_files=$(find rs -type f | wc -l)
echo restored_bytes=$(find rs -type f -printf '%s\\n' | python3 -c 'import sys;print(sum(int(x) for x in sys.stdin))')
(cd rs; find . -type f | sort | xargs sha256sum | sha256sum | cut -c1-64) | sed 's/^/restored_manifest=/'
if diff -r ../fx rs >/dev/null 2>&1; then echo byte_compare=equal; else echo byte_compare=DIFF; fi
echo store_bytes=$(du -sb data | cut -f1)
kill $SP; wait $SP 2>/dev/null; echo server_stopped=$(kill -0 $SP 2>/dev/null && echo 0 || echo 1)
cd ..; rm -rf a; echo arm_dir_removed=$([ -e a ] && echo 0 || echo 1)
'''


try:
    c, o, _ = ssh(f"umask 077; mkdir -m 700 {R} && echo ok; df -B1 --output=avail /dev/shm | tail -1; cut -d' ' -f1 /proc/loadavg; nproc")
    shm_free, load1, nproc = int(o.splitlines()[1]), float(o.splitlines()[2]), int(o.splitlines()[3])
    report["venue"] = {"shm_free_before": shm_free, "load1_before": load1, "nproc": nproc}
    if shm_free < MIN_SHM_FREE or load1 > MAX_LOAD1:
        raise SystemExit(f"resource gate: shm_free={shm_free} load1={load1}")
    for name, data in (("ssync", cli), ("ssync-server", srv)):
        c, o, _ = ssh(f"umask 077; cat > {R}/{name} && chmod 700 {R}/{name} && sha256sum {R}/{name} | cut -d' ' -f1", data)
        assert c == 0 and o == sha(data), f"digest mismatch {name}"
    c, o, _ = ssh(f"cd {R} && ldd ./ssync ./ssync-server | grep -c 'not found' || true")
    report["unresolved_libs"] = o
    c, o, _ = ssh(f"cd {R} && " + "bash -s", FIXTURE.encode(), t=600)
    report["fixture"] = kv(o)
    order = [("stock", ""), ("batch_small", "--batch-small")]
    seq = []
    for r in range(rounds):
        seq += order if r % 2 == 0 else order[::-1]
    for i, (arm, flag) in enumerate(seq):
        c, o, _ = ssh(f"cut -d' ' -f1 /proc/loadavg; df -B1 --output=avail /dev/shm | tail -1")
        load1, free = float(o.splitlines()[0]), int(o.splitlines()[1])
        if free < MIN_SHM_FREE or load1 > MAX_LOAD1:
            report["stopped"] = f"resource gate before run {i}: load1={load1} shm_free={free}"
            break
        c, o, e = ssh("bash -s", arm_script(arm, flag).encode(), t=1500)
        d = kv(o)
        for k in ("import_requests", "restore_requests", "pre_import_requests"):
            if k in d:
                d[k] = json.loads(d[k])
        d.update(arm=arm, order=i, script_exit=c, load1_before=load1, shm_free_before=free)
        report["arms"].append(d)
        print(json.dumps(d), flush=True)
        if "batch_blobs" not in d.get("health_caps", ""):
            report["stopped"] = "server did not advertise batch_blobs"
            break
finally:
    c, o, _ = ssh(f"rm -rf {R}; [ -e {R} ] && echo FAILED || echo verified; ls /dev/shm | grep -c ssync-batchab; "
                  f"df -B1 --output=avail /dev/shm | tail -1; pgrep -u $(id -u) -x 'ssync-server|ssync' | wc -l")
    lines = o.splitlines()
    report["cleanup"] = {"run_dir": lines[0], "residual_dirs": lines[1], "shm_free_after": int(lines[2]),
                         "residual_procs": lines[3]}
    json.dump(report, open(out_path, "w"), indent=1)
    print(json.dumps(report["cleanup"]))
