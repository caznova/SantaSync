# ติดตั้งและดูแล sSync server

## Storage extension safety (release status)

Do not enable `--managed-store` or `--enable-gc-sweep`: this release rejects either
configuration at startup, including on an empty directory. A version 1 directory is permanently excluded
from physical reclamation, and a managed store is a separate format, never a flag on an existing directory.
GC plans are reports only; candidate bytes and modeled receipts are not evidence of reclaimed disk space. Do
not delete candidates manually or convert an existing v1 directory by changing flags.
Checkpoint and plan-only GC are separately opt-in; consult `docs/PROTOCOL.md` for
their authorization and wire contract. Keep independent backups and verify restores.

A managed-format directory is created only with `ssync-server init-managed --data-dir <พาธ>`
on a path that does not exist yet; the command writes a single durable marker
(`format` containing `ssync-managed 1`) and nothing else. It refuses every existing
path — empty directory, v1 vault, file or symlink — and never converts one. A directory
whose marker is missing or incomplete (an interrupted init) stays refused until the
owner removes it by hand. A server opens a managed directory only when started with
the separate opt-in `--enable-managed` (`SSYNC_ENABLE_MANAGED`): that surface serves
staging reservations and the explicit two-step sealed sweep of protocol §11, never a
version 1 vault, and it never reclaims anything by itself — staging blocks are
released only when the operator calls the sweep seal and reclaim routes, and retained
bytes are permanent. Without the flag no server opens a managed directory.

**ข้อมูลใน data directory คือข้อมูลทั้งหมดของ server ถ้าหายจะสูญเสียทุกอย่าง** เก็บ backup แยกดิสก์และแยกสถานที่ และซ้อมกู้คืนเสมอ Server ไม่มีกุญแจและถอดรหัสไม่ได้ ต้องเก็บรหัสผ่านและกุญแจกู้คืนของ client แยกไว้อย่างปลอดภัยด้วย backup ของ server อย่างเดียวไม่พอ

คำสั่งต่อไปนี้สำหรับ Linux ที่ติดตั้ง Docker Engine, Docker Compose plugin, Tailscale, bash, Python 3 (สำหรับล็อกระหว่างสำรองข้อมูล) และเครื่องมือพื้นฐานของ Debian/Ubuntu แล้ว และรันจากโฟลเดอร์ repository นี้ คำสั่ง Docker ใช้ `sudo` ตัวอย่างใช้ Docker แบบปกติที่ไม่มี user namespace remapping; ถ้าใช้ rootless หรือ remapping ต้องปรับ ownership ของ bind mount ให้ UID/GID 10001 ใน container เขียนได้ก่อน

## ติดตั้งครั้งแรก

1. เชื่อมเครื่องเข้ากับ tailnet และตรวจ IPv4 ของเครื่อง (ต้องเป็น IP ของเครื่องนี้จริง ไม่ใช่ IP ตัวอย่าง):

```bash
sudo tailscale up
tailscale ip -4
```

จำกัดสิทธิ์ tailnet ด้วย Tailscale ACL/โดยนโยบายของ tailnet ให้เฉพาะอุปกรณ์ที่ไว้ใจเข้าพอร์ต 8787 ได้ อย่าตั้ง port forwarding บน router หรือเปิดพอร์ตสาธารณะ HTTP ไม่มี TLS นอก Tailscale ไม่ควรใช้ Docker published port โดยพึ่ง firewall ของ host เพียงอย่างเดียว

2. เตรียม directory และ token แรก (ห้ามใช้ไฟล์ token ร่วมกับผู้ที่ไม่ไว้ใจ):

```bash
sudo install -d -m 750 -o 10001 -g 10001 /srv/ssync/data
sudo install -d -m 750 -o root -g 10001 /srv/ssync
sudo install -m 640 -o root -g 10001 /dev/null /srv/ssync/tokens
./deploy/gen-token.sh | sudo tee -a /srv/ssync/tokens >/dev/null
cp deploy/.env.example deploy/.env
nano deploy/.env
```

ใน `deploy/.env` ตั้ง `SSYNC_RUN=container` เมื่อติดตั้งด้วย Docker ใช้ Docker engine/context เดียวกับบริการเสมอ: บนเครื่องที่จะรันบริการ ใช้ `sudo docker info --format '{{.ID}}'` แล้วคัดลอกเลขที่ได้ลง `SSYNC_ENGINE_ID=` ในไฟล์นี้เพียงครั้งเดียว เครื่องมือ offline จะหยุดถ้าไม่ใช่ engine นี้ อย่าเปลี่ยนเลขเพื่อข้ามข้อผิดพลาด ให้ตรวจ context, socket และ mount ก่อน (โหมด native ไม่ต้องตั้งเลขนี้) แล้วเปลี่ยน `SSYNC_TAILSCALE_IP` เป็น IPv4 ที่ได้จาก `tailscale ip -4` จริง ตรวจ path อีกสองค่าตามที่สร้างไว้ ใช้ absolute path ไม่มีช่องว่าง ไฟล์นี้เป็น shell configuration ที่ `backup.sh` โหลดด้วย จึงต้องแก้เป็น `KEY=value` แบบธรรมดาและห้ามนำไฟล์จากแหล่งที่ไม่ไว้ใจมาใช้ ห้ามใส่ token ในไฟล์นี้หรือ Compose ไฟล์ token อ่านได้โดย root และกลุ่ม GID 10001 เท่านั้น; ตรวจสมาชิกกลุ่มบน host และจำกัดสิทธิ์ Docker เพราะผู้ใช้ Docker ควบคุมไฟล์และ container ได้

ให้ mount ดิสก์ที่ `/srv/ssync` แล้วสร้าง `data/` ข้างใน ไม่ใช้รากของดิสก์เป็น data directory เพราะแม้แต่ `lost+found` ก็ทำให้ไม่ใช่ directory ว่าง ใช้ filesystem เช่น ext4 หรือ APFS ไม่ใช้ FAT/exFAT ซึ่งไม่มี hard link ให้ `tmp/` และ `blobs/` อยู่ใน mount เดียวกันเพื่อให้ rename ได้แบบ atomic และไม่ชี้ `tmp/` กลับมาที่ data directory หรือ `blobs/`

หากเริ่มครั้งแรกแล้วไฟดับ ให้เริ่มด้วย directory เดิมได้เลย: `LOCK`, `blobs/` ว่าง และไฟล์ชั่วคราว `.ssync-*` ใน `tmp/` ยังนับว่าเป็นการเริ่มครั้งแรกที่ไม่เสร็จ หากพบว่าขาด `journal` หรือ `blobs/` ในชุดข้อมูลที่เคยใช้งาน ให้ตรวจ path และกู้ backup ทั้งชุด ห้ามสร้างไฟล์หรือโฟลเดอร์เปล่าแทนของที่หาย

3. สร้างและเริ่ม server:

```bash
sudo docker compose --env-file deploy/.env -f deploy/compose.yaml config
sudo docker compose --env-file deploy/.env -f deploy/compose.yaml up -d --build
sudo docker compose --env-file deploy/.env -f deploy/compose.yaml ps
curl --fail "http://$(tailscale ip -4):8787/v1/health"
```

ก่อนเปิดพอร์ต server ต้องไล่รายการไฟล์ใน `blobs/` ทั้งหมดเพื่อสร้าง index; ดิสก์ที่ช้ากับ 500,000 ไฟล์อาจใช้เวลาหลายนาที healthcheck ให้เวลาเริ่มต้น 30 นาที แต่รายงาน healthy ทันทีที่ตรวจสำเร็จ ไม่ต้องรอครบช่วงนี้

ต้องได้ `status` เป็น `ok` และ `protocol` เป็น 1 ตรวจจากอุปกรณ์อีกเครื่องใน tailnet ด้วย และตรวจจากเครือข่ายภายนอกว่าเข้าพอร์ตนี้ไม่ได้ หาก Tailscale IP เปลี่ยนให้แก้ `.env` แล้ว `up -d` ใหม่ การ bind เฉพาะ IP ของ Tailscale ไม่ใช่การตั้ง TLS

## รันบน Mac โดยไม่ใช้ Docker

ค่าเริ่มต้น `127.0.0.1:8787` ใช้ได้เฉพาะจากเครื่องเดียวกัน หากต้องการให้มือถือใน tailnet เข้าถึงได้ ให้ระบุ IPv4 ส่วนตัวของ Mac จาก Tailscale โดยตรง ไม่ใช้ `0.0.0.0` และไม่เปิด port forwarding:

```bash
cargo build --release --locked -p ssync-server
mkdir -p "$HOME/.ssync"
chmod 700 "$HOME/.ssync"
(umask 077; ./deploy/gen-token.sh >> "$HOME/.ssync/tokens")
IP="$(tailscale ip -4)" && test -n "$IP" && \
  target/release/ssync-server --listen "$IP:8787" \
    --data-dir "$HOME/.ssync/data" --tokens-file "$HOME/.ssync/tokens"
```

สำหรับเครื่องที่ใช้แบบ native ให้คัดลอก `deploy/.env.example` เป็น `deploy/.env` ตั้ง `SSYNC_RUN=native`, `SSYNC_HOST_DATA_DIR` เป็น absolute path ของ `$HOME/.ssync/data` และ `SSYNC_BIN` เป็น absolute path ของ `target/release/ssync-server` ห้ามสลับวิธีรันกับ data directory เดิม

สร้าง token ครั้งแรกเท่านั้น จัดเก็บไฟล์ token นอก data directory หยุด server ก่อนคัดลอกข้อมูล และใช้ `./deploy/restore-check.sh <สำเนา>` ตรวจสำเนาที่กู้คืน

เมื่อรันเป็นบริการของ launchd ค่า open-file limit ไม่ได้มาจาก `ulimit` ของ terminal ตรวจค่าเริ่มต้นด้วย `launchctl limit maxfiles` (soft limit อาจเป็น 256) ถ้าต้องการรองรับหลาย connection ให้ใส่ใน `<dict>` หลักของ plist ของบริการนี้ เช่น:

```xml
<key>SoftResourceLimits</key>
<dict><key>NumberOfFiles</key><integer>4096</integer></dict>
<key>HardResourceLimits</key>
<dict><key>NumberOfFiles</key><integer>4096</integer></dict>
```

สำหรับ LaunchDaemon หลังบันทึกให้โหลด plist ใหม่ด้วย `sudo launchctl bootout system /Library/LaunchDaemons/org.ssync.server.plist` แล้ว `sudo launchctl bootstrap system /Library/LaunchDaemons/org.ssync.server.plist` (เปลี่ยนชื่อไฟล์ให้ตรงกับที่ติดตั้ง) Server คำนวณจำนวน connection จาก soft limit ของ process จริงและกัน descriptor ไว้ให้ไฟล์ เมื่อเต็ม client ใหม่ต้องรอในคิวของระบบ ไม่ควรเปิดพอร์ตให้เครื่องที่ไม่ไว้ใจ

## เพิ่ม token สำหรับอุปกรณ์

แต่ละบรรทัดคือหนึ่ง token ตัวอย่างเพิ่มหนึ่งบรรทัดโดยไม่แทนที่ไฟล์ bind mount เดิม แล้ว restart เพื่อให้โหลดรายการใหม่:

```bash
./deploy/gen-token.sh | sudo tee -a /srv/ssync/tokens >/dev/null
sudo docker compose --env-file deploy/.env -f deploy/compose.yaml restart server
sudo tail -n 1 /srv/ssync/tokens
```

ส่ง token บรรทัดสุดท้ายให้อุปกรณ์ผ่านช่องทางปลอดภัย ห้ามเผยแพร่หรือใส่ใน repository คำสั่ง `tail` แสดง token ใหม่บนหน้าจอ ระวัง screen sharing และ log ของ terminal การถอนสิทธิ์ให้แก้ไฟล์เดิมโดยคง inode เดิม (ไม่ใช้ editor ที่แทนที่ไฟล์ด้วย rename) แล้ว restart และตรวจว่ามี token ถูกต้องอย่างน้อยหนึ่งตัว

## การเฝ้าระวังและควบคุมการทำงาน (operations)

คุณสมบัติเหล่านี้เปิดทีละอย่าง ปิดค่าเริ่มต้นทั้งหมด โหมด legacy (token เดี่ยว ไม่ตั้ง flag) ทำงานเหมือนรุ่นก่อนทุกไบต์ รายละเอียดครบทั้งหมดอยู่ใน `docs/SERVER_CONTRACT.md` หัวข้อ Operations และ `docs/PROTOCOL.md` หัวข้อ 4

**โหมด named credentials และการถอนสิทธิ์ทันที** เริ่ม server ด้วย `--named-tokens-file <ไฟล์>` (สิทธิ์ไฟล์ 0600) ไฟล์มีบรรทัดรูปแบบ `name role bearer` เช่น `phone ro <token>` โดย `role` เป็น `ro` (อ่านอย่างเดียว) หรือ `rw` (อ่านและเขียน) ใช้แทน `--tokens-file` เดิม (ห้ามใช้พร้อมกัน) การถอนสิทธิ์ทำได้ทันทีโดยไม่ต้อง restart: แก้ไฟล์โดยคง inode เดิม (ใช้ `cat > file` กับไฟล์ชั่วคราวใน directory เดียวกันแล้ว `mv` แบบ rename ภายใน filesystem เดียวกันก็ได้) แล้วส่ง `SIGHUP` ให้ process (`kill -HUP <pid>` หรือ `docker kill --signal=HUP <container>`) ถ้าไฟล์ใหม่เสียหรือ revision ไม่ถูกต้อง server ยังใช้รายการเดิมต่อไปและไม่มีผลข้างเคียง ลองซ้ำได้ปลอดภัย การ reload ที่สำเร็จตัดสิทธิ์คำขอใหม่ทันทีและอาจตัดคำขอที่กำลังรันของ token ที่ถูกถอนด้วย 401 หมายเหตุ: สัญญาณ SIGHUP ใช้สำหรับ reload เท่านั้น

**จำกัดปริมาณ (`--enable-limits`)** ใช้กับไฟล์ ops config (`--ops-config`) ที่มีตาราง `[limits]` ครบทั้ง 8 คีย์ (ค่าเริ่มต้น: 20 คำขอ/วินาที burst 40 ต่อ token, 200/400 รวมทั้ง server, 10/20 งบประมาณการปฏิเสธ, 2/8 อัปโหลดพร้อมกัน) คำขอที่เกินงบได้ `429 rate_limited` หรือ `429 upload_busy` พร้อม `Retry-After` client ต้องรอตาม header แล้วลองใหม่ ไฟล์ถูกตรวจทั้งไฟล์ตอนเริ่ม ถ้าเสีย server ไม่ start เลย

**บันทึกเหตุการณ์ (`--audit-json`)** เขียนเหตุการณ์ `ssync.audit.v1` แบบ JSON หนึ่งบรรทัดต่อเหตุการณ์ลง stderr ของ process (ดูผ่าน `docker logs` หรือ journald ตามปกติ) ไม่มี token, body, blob id หรือ path ในเหตุการณ์ ถ้า stderr ช้า ระบบจะทิ้งเหตุการณ์แทนการหน่วงการเขียน และรายงานจำนวนที่ทิ้งใน `ops.audit_dropped_total`

**สถิติขยาย (`--ops-stats`)** เพิ่ม object `ops` ใน `GET /v1/stats` (ต้องแนบ bearer เหมือนเดิม โหมด ro อ่านได้) และ field `live` ใน `GET /v1/health` ทั้งสองมี `Cache-Control: no-store` นับเป็นค่า process-local รีเซ็ตเมื่อ restart

**คำเตือนพื้นที่ดิสก์ (ตาราง `[disk]`)** ตั้ง `disk_warning_bytes` เป็นจำนวนไบต์ว่างขั้นต่ำที่ต้องการ เช่น `1073741824` (ค่าเริ่มต้น 1 GiB เมื่อเปิด audit หรือ ops-stats, `0` ปิดการสุ่มตรวจ, ค่าอื่นต้องเกิน 256 MiB) เมื่อพื้นที่ต่ำกว่าเกณฑ์ ระบบรายงาน `disk_state: low` (เคลียร์เมื่อว่างเกินเกณฑ์ + 128 MiB) พร้อมเหตุการณ์ audit หรือบรรทัด diagnostics บน stderr **คำเตือนนี้ไม่เปลี่ยนสถานะ health หรือรหัสตอบใด ๆ** การเขียนยังปกติจนกว่าจะชน hard floor เดิม (507) เมื่อเห็น `low` ให้เพิ่มพื้นที่หรือเคลียร์ไฟล์นอก vault อย่าลดเกณฑ์เพื่อแก้อาการ และอย่าลบไฟล์ใน data directory ด้วยมือ

ตัวอย่างไฟล์ ops config:

```toml
[limits]
requests_per_second = 20
request_burst = 40
global_requests_per_second = 200
global_request_burst = 400
auth_denials_per_second = 10
auth_denial_burst = 20
uploads_per_credential = 2
uploads_global = 8

[disk]
disk_warning_bytes = 1073741824
```

หมายเหตุ multi-vault: ทุกอย่างข้างต้นเป็นระดับ process ในรุ่นนี้ เมื่อเปิดโหมดหลาย vault ในอนาคต แต่ละ vault จะมี scrub state, counters และการเขียนของตัวเอง; เพดานรวมของ process คงเดิม (200/400, อัปโหลด 8) พร้อม cap ต่อ vault (100/200, 4) เป็นค่าเริ่มต้น; limits เปิดอัตโนมัติในโหมดนั้น; stats เห็นเฉพาะ vault ที่เลือก

**scrub** เครื่องมือตรวจ blob แบบ bounded รองรับในรุ่นถัดไปที่จะเพิ่ม local ops socket รุ่นนี้ยังไม่มีคำสั่ง scrub และไม่มีการสแกนอัตโนมัติ (`scrub_enabled` เป็น `false` เสมอ)

## อัปเกรด

นำ source รุ่นที่ต้องการและผ่านการตรวจแล้วมาไว้ใน repository นี้ก่อน จากนั้นสำรองข้อมูลตามขั้นตอนด้านล่าง แล้วสร้าง image ใหม่และ recreate container:

```bash
sudo docker compose --env-file deploy/.env -f deploy/compose.yaml up -d --build --force-recreate
sudo docker compose --env-file deploy/.env -f deploy/compose.yaml ps
curl --fail "http://$(tailscale ip -4):8787/v1/health"
```

ใช้ bind mount `/data` ตาม compose ทุกครั้ง หากรัน image โดยไม่ mount ข้อมูลจะอยู่ใน container ที่หายไปเมื่อ recreate อย่าลบ data directory หรือ volume ระหว่างอัปเกรด ตรวจสุขภาพและทดสอบ client ก่อนเลิกเก็บ backup รุ่นก่อนหน้า

## เซิร์ฟเวอร์ไม่เริ่มทำงาน

อย่าเพิ่งลบไฟล์หรือเริ่ม vault ใหม่ ปิด sync บนมือถือทุกเครื่องก่อน อ่านข้อผิดพลาดทั้งชุดจาก Compose โดยเทียบคำในตารางกับ **ทุกบรรทัด รวมทั้งทุกสาเหตุใต้ `Caused by:`** ไม่ใช่เฉพาะบรรทัดสุดท้าย:

```bash
sudo docker compose --env-file deploy/.env -f deploy/compose.yaml logs --tail 60 server
```

สำหรับ Mac ดู `deploy/org.ssync.server.plist.example` เป็นตัวอย่าง LaunchDaemon เปลี่ยนชื่อผู้ใช้และ absolute path ทุกแห่งให้ตรงกับเครื่อง รวมทั้ง IP สำหรับมือถือ ให้บริการรันด้วยผู้ใช้เจ้าของข้อมูล ไม่ใช่ root สร้าง `.ssync` ก่อนตามหัวข้อ Mac ตัวอย่างส่ง stderr ไปที่ `.ssync/server.err` ของผู้ใช้นั้น อ่านด้วย:

```bash
tail -n 60 "$HOME/.ssync/server.err"
```

| ข้อความหรือคำสำคัญ | ทำอย่างไร |
|---|---|
| `journal at offset 0`, `invalid journal header`, `unsupported journal format` | ตรวจ path และรุ่น server ถ้าส่วนหัวเสีย ให้กู้ backup ที่ตรวจแล้วไปที่ใหม่ ไม่ใช้ recover กับส่วนหัวที่เสีย |
| `journal evidence search budget exhausted` | ระบบยังพิสูจน์ไม่ได้ว่าส่วนที่เสียไม่มีเฟรมดี จึงยังไม่ตัดไฟล์ หยุด sync เก็บต้นฉบับ อ่านวิธี `recover.sh` ด้านล่าง ต้องมีที่ว่างสำหรับสำเนา journal ทั้งไฟล์ |
| `journal at offset` อื่น ๆ เช่น `valid frame after damage`, `foreign or displaced frame`, `invalid suffix larger than one frame`, `gap or repeat`, `duplicate record id`, `ETag mismatch`, `log without a current vault header`, `invalid device`, `invalid record length`, `unexpected journal header` | หยุด sync และอ่านวิธี `recover.sh` ด้านล่าง เก็บต้นฉบับไว้ก่อน |
| `unsupported old meta.sqlite layout` | เลือก directory ของรุ่นที่ถูกต้อง ไม่ผสมชุดข้อมูลและไม่ลบไฟล์เพื่อให้เริ่มได้ รุ่นนี้ไม่ย้ายข้อมูลจากรุ่นทดลองเก่า |
| `missing blobs/`, `missing journal`, `open journal`, `publish initialized journal` | ตรวจ mount และสิทธิ์ ถ้าไฟล์หายจริงให้กู้ทั้งชุดด้วย `restore.sh` ไปที่ใหม่ |
| `journal without LOCK`, `Missing source LOCK` | หยุดบริการและ supervisor ทั้งหมด ตรวจว่าไม่มี server ใช้ directory นี้ ก่อน start หรือ backup ให้ผู้ใช้บริการสร้าง `LOCK` ว่าง **เฉพาะเมื่อไฟล์หายจริง** (เช่น `touch /path/to/data/LOCK`) ถ้าเป็นสำเนาที่แน่ใจว่าหยุดแล้ว ให้ใช้ `verify --source-stopped` หรือ `restore.sh --source-stopped BACKUP NEW_DATA_DIRECTORY` แทน อย่าลบหรือแทนที่ LOCK ที่มีอยู่ |
| `cannot acquire data directory LOCK` | ปิดบริการหรือโปรแกรมอื่นที่เปิด directory นี้อยู่ ไม่ลบ LOCK |
| `unknown LOCK marker`, `invalid LOCK`, `invalid data directory entry`, `missing LOCK` | ตรวจว่าเลือก data directory ถูกชุด ไม่มี symbolic link ถ้าไฟล์เสียให้กู้สำเนาที่ตรวจแล้ว |
| `invalid blob filename`, `misplaced blob`, `invalid sized blob`, `shard`, `not a regular blob` | ดู path ในข้อความ แยกไฟล์ที่ไม่ใช่ของ vault ออกหลังสำรอง ถ้าเป็นไฟล์ของ vault ให้ตรวจ backup ก่อน อย่าเดาชื่อใหม่ |
| `open-file limit` | เพิ่ม soft/hard limit ของบริการตามตัวอย่าง launchd ด้านบน แล้วโหลดบริการใหม่ |
| `is a separate mount; mount the directory` | ให้ mount ทั้ง data directory ในครั้งเดียว ไม่ mount แยกไฟล์ `journal` แล้วเริ่มใหม่ |
| `missing space for journal evidence`, `cannot save journal evidence`, `No space left`, `disk is full`, `quota` | เพิ่มที่ว่าง **นอก** data directory บนดิสก์ที่ระบุ แล้วเริ่มอีกครั้ง |
| `Permission denied`, `cannot create`, `hard links`, `atomic rename`, `different filesystems`, `tmp is` | แก้สิทธิ์และ mount ให้ผู้ใช้บริการเขียนได้ และให้ tmp กับ blobs อยู่ใน filesystem เดียวตามหัวข้อติดตั้ง |
| `cannot bind listen address` | ตรวจ IP ของ Tailscale และพอร์ตว่ามีบริการอื่นใช้หรือไม่ |
| `token` หรือ `SSYNC_TOKENS` | ตรวจไฟล์ token และสิทธิ์อ่านตามหัวข้อติดตั้ง ไม่ส่งค่า token ใน log ให้ผู้อื่น |
| `cannot announce listening address` | แก้ปลายทาง stdout ของบริการให้เขียนได้ แล้วเริ่มใหม่ |
| I/O error หรือข้อความอื่น | หยุดบริการ เก็บข้อความและต้นฉบับ ตรวจสุขภาพดิสก์ก่อนกู้ ไม่ลบไฟล์เพื่อให้เริ่มได้ |

อย่าเปิด data directory ใน Finder แต่ถ้า Finder เคยเขียน `.DS_Store` ไว้ใน `blobs/` ไฟล์นี้ไม่เป็นอันตราย ไม่ต้องลบ Server จะข้ามไฟล์ และ `verify` จะแจ้งเป็นหมายเหตุ

ถ้า client ได้ `507 insufficient_storage` แปลว่าที่ว่างชนระดับที่ server กันไว้ (256 MiB หลังหักความยาวของข้อมูลที่กำลังรับ) หรือไม่มี inode เหลือให้ทดสอบระบบไฟล์เมื่อเริ่มบริการ **ยังอ่านข้อมูลได้** เมื่อเพิ่มที่ว่างหรือ inode แล้ว server จะทดสอบใหม่เมื่อมีคำขอเขียน (ไม่เกินนาทีละครั้ง) หยุดส่งไฟล์ใหญ่ เพิ่มที่ว่างนอก vault หรือย้ายไปดิสก์ที่ใหญ่กว่า อย่าลบ blob หรือ log เอง

หลังเครื่องดับ server อ่าน `journal` ตั้งแต่ต้น ถ้าทุกเฟรมถูกต้องจะเริ่มทันที ไม่ย้ายข้อมูล ถ้ามีเพียงเศษท้ายที่ไม่มีเฟรมที่ตรวจผ่าน server จะเก็บเศษท้ายไว้ใน `journal.tail-<เวลา>` และซิงก์ก่อนตัดออก กรณีนี้ต้องมีที่ว่างเท่าขนาดเศษท้ายเท่านั้น ถ้าเห็น `cannot save journal evidence` ให้เพิ่มที่ว่างนอก vault และตรวจสิทธิ์ อย่าลบ journal ถ้าเฟรมสุดท้ายเสียเพียงเฟรมเดียวจะแยกไม่ออกจากไฟดับขณะเขียน ตรวจประวัติกับ client และ backup ก่อนเขียนต่อเมื่อสงสัยว่าดิสก์เสีย

หากอ่าน log หรือส่ง record เดิมซ้ำแล้วได้ `500` และใน log ของ server มี `journal at offset` ให้หยุด sync และหยุดบริการก่อน ทำสำเนาทั้ง data directory ไว้ต่างดิสก์ แล้วตรวจสำเนาด้วย `restore-check.sh` อย่าถือว่า record นั้นถูกยืนยัน เมื่อชื่อ `LOCK` หายหรือชี้ไปอีกไฟล์ ให้หยุดบริการและตรวจ path ก่อนเช่นเดียวกับเมื่อ `journal` ถูกแทนที่ เมื่อพบเฟรมเสีย (รวมถึง vault header) server จะตอบ `500` ต่อการเขียน log และ header จนกว่าจะหยุดและเริ่มใหม่ ยังอ่านเฟรมที่ตรวจผ่านได้ การเริ่มบริการใหม่จะตรวจ journal ตามกติกาเดียวกับหลังไฟดับ ถ้าเสียเฉพาะเฟรมสุดท้ายอาจเก็บเฟรมนั้นเป็นหลักฐานแล้วตัดออกได้

### เมื่อ server ปฏิเสธ journal ที่เสียกลางไฟล์

ตรวจดิสก์และ path ให้แน่ใจ ถ้าเป็นไปได้เก็บต้นฉบับไว้ต่างดิสก์ ก่อนกู้ด้วยคำสั่งเดียว (native ใช้ผู้ใช้ของบริการ ไม่ใช้ sudo):

```bash
sudo ./deploy/recover.sh
```

โหมด Compose สคริปต์หยุด service ก่อนและไม่เริ่มให้เอง บน Mac ให้ใช้ `./deploy/recover.sh` ในบัญชีเจ้าของข้อมูล หากรันใน Terminal ให้หยุด process นั้นก่อน ถ้าใช้ LaunchDaemon สคริปต์จะถอน job ด้วย `sudo launchctl bootout system/org.ssync.server` ให้เอง (ถ้าใช้ Label อื่นให้ตั้ง `SSYNC_LAUNCHD_LABEL` ใน `deploy/.env` ให้ตรงก่อน) เฉพาะคำสั่งถอน job เท่านั้นที่ใช้สิทธิ์ sudo เมื่อเทียบผลกับมือถือและยอมรับแล้วจึงโหลดด้วย `sudo launchctl bootstrap system /Library/LaunchDaemons/org.ssync.server.plist` โดยใช้ path ของ plist ที่ติดตั้งจริง เมื่อกู้ต้องมีที่ว่างสำหรับ **สำเนา journal ทั้งไฟล์** สคริปต์แจ้ง offset แรกที่เสีย จำนวน header และ head ที่จะเก็บ และเลขของเฟรมที่ตรวจได้หลังจากนั้น เก็บต้นฉบับชื่อ `journal.damaged-<เวลา>` แล้วตัด `journal` ให้เหลือเฉพาะส่วนต้นก่อนความเสียหาย record หลังจุดนั้นอาจเคยรับคำยืนยันแล้ว จะเหลืออยู่ในไฟล์หลักฐานเท่านั้น ถ้าพื้นที่ไม่พอให้เพิ่มที่ว่างนอก vault แล้วลองใหม่ ถ้าไม่มีส่วนหัวที่ดีให้กู้ backup แทน

ดู `recovered log_head=<เลข>` เทียบกับเลข **และประวัติ** ที่มือถือจำได้รวมทั้ง backup ก่อนอนุญาตให้เขียนอีก **เมื่อยอมรับผลแล้วเท่านั้น** เริ่มด้วย `sudo docker compose --env-file deploy/.env -f deploy/compose.yaml up -d server` หรือเริ่มบริการ native ตามเดิม แล้วจึงเปิด sync บนมือถือ `recover` ไม่รวมประวัติที่ขาดเข้าด้วยกัน ไม่เปลี่ยน journal ที่เริ่มได้ และไม่เริ่มบริการให้เอง เก็บหลักฐานแยกดิสก์จนกว่าจะมั่นใจ สำเนาที่ชื่อ `journal.tail-*` ลบได้เมื่อไม่ต้องการหลักฐานแล้ว

ถ้าหายไปทั้งเฟรมจากท้าย journal โดยไม่มีร่องรอย `verify` และ server ตรวจจาก directory นี้เพียงอย่างเดียวไม่ได้ Client ที่จำ head ก่อนหน้าได้จะตรวจพบเมื่อ head ถอยหลัง ให้หยุดซิงก์ทุกเครื่อง เก็บสำเนา server และข้อมูล client ไว้ เทียบ head และประวัติกับ backup ที่ไว้ใจได้ก่อนกลับมาเขียน

## สำรองข้อมูล

ต้องหยุด server ตลอดเวลาที่คัดลอกตามสัญญา ไม่ใช้ `cp` ขณะ server ทำงาน สคริปต์หยุด Compose service รอให้หยุด คัดลอกทั้ง directory แล้วเริ่มใหม่เฉพาะเมื่อเดิมกำลังทำงาน ห้ามสั่ง start/restart พร้อมกัน และต้องแน่ใจว่าไม่มี server หรือโปรแกรมอื่นเขียน directory นี้ระหว่างสำรอง ต้องรวมไฟล์ `LOCK` ใน backup เพราะมีเครื่องหมายว่า directory นี้เคยมีฐานข้อมูลแล้ว ใช้ data directory หนึ่งกับ server แบบเดียวเท่านั้น (native หรือ container) ห้ามสลับหรือเปิดร่วมกัน สคริปต์ใช้โหมด `SSYNC_RUN` จาก `deploy/.env` เท่านั้น โหมด container ต้องล็อกทั้ง host และ container ตลอดการคัดลอก เพราะ Docker Desktop อยู่คนละ kernel ถ้าติดต่อ engine ไม่ได้จะหยุดทันที ไม่มีการลดเหลือเพียง host LOCK โหมด native เจ้าของต้องหยุดบริการก่อนเองและสคริปต์ถือ host LOCK ปลายทางต้องยังไม่มีอยู่และอยู่นอก data directory (รวม symlink) ตัวอย่างปลายทางอยู่บนดิสก์ backup ที่ mount แล้ว:

```bash
sudo mkdir -p /mnt/ssync-backups
sudo ./deploy/backup.sh "/mnt/ssync-backups/$(date +%Y%m%d-%H%M%S)"
```

ต้องมีพื้นที่สำหรับข้อมูลทั้งหมดและ downtime สำหรับคัดลอก ซิงก์ และอ่านเทียบต้นทางกับสำเนาทุกไฟล์ก่อนเผยแพร่ ขณะคัดลอกชื่อปลายทางลงท้าย `.incomplete` ถ้าล้มเหลวห้ามใช้หรือเปลี่ยนชื่อเอง ให้สำรองใหม่โดยใช้ชื่อใหม่ ตรวจข้อความ restart และสถานะด้วย `sudo docker compose --env-file deploy/.env -f deploy/compose.yaml ps` เก็บ backup แยกเครื่อง/สถานที่ ทดสอบอ่านจริง และป้องกันสิทธิ์เข้าถึง สำรองอย่างสม่ำเสมอโดยเจ้าของอาจตั้ง scheduler เองหลังทดสอบแล้ว; ที่นี่ไม่ได้ติดตั้งงานอัตโนมัติ

## ซ้อมกู้คืน

สำหรับการซ้อมแบบครบวงจร (ติดตั้ง → ใส่ข้อมูล → ตรวจ → สำรอง → จำลองเครื่องหาย → กู้คืน → อ่านข้อมูลคืนทุกไบต์ เช่นเดียวกับที่ชุดทดสอบ `deploy/test-recovery-rehearsal.sh` รันบน directory ชั่วคราวของตัวเองโดยอัตโนมัติ) ให้ทำตามลำดับด้านล่างนี้บนเครื่องจริง

ตรวจ directory จริงด้วย `sudo ./deploy/verify.sh` (native ใช้ `./deploy/verify.sh` ด้วยผู้ใช้ของบริการ) หลังหยุด server แล้วเท่านั้น ห้ามใช้ binary บน host ตรวจ directory ที่ container ให้บริการ เพราะบน Docker Desktop ล็อกคนละ kernel

ใช้ backup ที่คัดลอกตอน server หยุดแล้วเท่านั้น ตรวจตรงที่เก็บ ไม่ทำสำเนาไปไว้ใน `/tmp` โหมด container จะ mount แบบอ่านอย่างเดียว โหมด native ใช้ binary ของเครื่อง ไม่ต้องใช้ token:

```bash
sudo ./deploy/restore-check.sh /mnt/ssync-backups/20260101-120000
```

การตรวจถือ `LOCK` และปฏิเสธ directory ที่มี server ใช้อยู่ ต้องเผื่อเวลาอ่านข้อมูลทั้งหมด (2 TB คืออ่าน 2 TB) มี progress ทาง stderr บรรทัดสุดท้าย `verified blobs=<n> bytes=<n> log_head=<n> problems=<n>` ต้องมี `problems=0` และ exit status 0 หากล้มเหลวตรวจข้อความปัญหาและสิทธิ์ของผู้ใช้บริการ ห้ามใช้สำเนาที่ไม่ผ่าน

**เมื่อต้องกู้จริง:** หยุดบริการและ sync บนมือถือ เก็บ directory เดิมไว้ ไม่คัดลอกทับ เลือกชื่อใหม่บนดิสก์ที่มีที่พอสำหรับ backup ทั้งชุด ตัวอย่าง:

```bash
sudo ./deploy/restore.sh /mnt/ssync-backups/20260101-120000 /srv/ssync/data-restored
```

สคริปต์ถือ LOCK ของต้นทางตลอดการคัดลอก เช่นเดียวกับ backup (โหมด container ล็อกทั้งสองฝั่ง) ถ้าล็อกไม่ได้จะไม่คัดลอก ให้หยุดบริการที่ใช้ต้นทางก่อน ไม่ต้องลบ LOCK

ถ้าต้นทางมี `journal` แต่ไม่มี `LOCK` เครื่องมือจะไม่ถือว่าบริการหยุดแล้วโดยอัตโนมัติ หลังยืนยันแล้วว่าไม่มี server ใช้ต้นทาง ใช้ `restore-check.sh --source-stopped BACKUP` เพื่อตรวจแบบอ่านอย่างเดียว หรือ `restore.sh --source-stopped BACKUP NEW_DATA_DIRECTORY` เพื่อกู้ไปที่ใหม่ (เมื่อตรวจ journal ผ่าน สคริปต์จะบันทึก `ssync-data 1` ใน LOCK ของสำเนา ตรวจอ่านกลับและซิงก์ก่อนเผยแพร่ ห้ามสร้าง LOCK ว่างแทนบนสำเนาที่ตรวจแล้ว) ส่วน `verify.sh --source-stopped` ใช้ตรวจใน lock domain ที่ตั้งค่าไว้ ตัวเลือกนี้ไม่ข้าม lock ที่มีผู้ถืออยู่ สคริปต์จะลบเฉพาะไฟล์ scratch ของ server ใน `tmp/` บนสำเนาด้วยสิทธิ์ผู้ใช้บริการ ถ้าลบไม่ได้จะระบุ path และไม่ประกาศว่าสำเร็จ

หากการกู้ครั้งก่อนถูกขัดจังหวะ สคริปต์จะไม่ใช้ `<ปลายทาง>.incomplete` ซ้ำ ให้ตรวจสำเนาที่ค้างก่อนลบ หรือเลือกชื่อปลายทางใหม่ ปลายทางต้องยังไม่มีหรือว่างจริง ๆ สคริปต์จะไม่รับ backup ชื่อ `.incomplete` จะคัดลอก ซิงก์ และตรวจข้อมูลที่คัดลอกก่อนให้ชื่อจริง เมื่อสำเร็จให้เปลี่ยน `SSYNC_HOST_DATA_DIR` ใน `deploy/.env` เป็น path ที่สคริปต์พิมพ์ สำหรับ native ต้องแก้ `--data-dir` ในคำสั่งหรือ plist ด้วย จากนั้นจึงเริ่มบริการและตรวจ head จาก client การกู้ backup จะเสียรายการที่เขียนหลังเวลาสำรอง

`restore.sh` ตรวจสิทธิ์บนสำเนาก่อนประกาศว่าใช้งานได้: โหมด native ต้องรันด้วยบัญชีผู้ใช้ของบริการ ไม่ใช้ root; โหมด container ตรวจใน container ด้วย UID/GID 10001 สคริปต์ตรวจ directory ที่ต้องเขียน และเปิด `journal`, `LOCK` (ถ้ามี) และไฟล์ blob เพื่ออ่าน/เขียนโดยไม่แก้เนื้อหา หากจำเป็นจะเพิ่มสิทธิ์เฉพาะเจ้าของบนสำเนา ไม่เปลี่ยนสิทธิ์ของ backup สคริปต์ทดสอบสร้างไฟล์ ทำ hard link เปลี่ยนชื่อและลบใน `tmp/` จริงด้วยผู้ใช้บริการ แม้ใน directory ว่าง หากตรวจไม่ผ่าน ดู path ที่ระบุ ตรวจบัญชีผู้ใช้ สิทธิ์และ mount แล้วกู้ไปชื่อใหม่ อย่านำ `.incomplete` ไปใช้เป็น data directory

ทั้ง backup และ restore เรียก `fsync` กับไฟล์และ directory ในสำเนาก่อนเปลี่ยนชื่อ และซิงก์ directory แม่หลังเปลี่ยนชื่อ บน Mac นี่คือการให้ระบบไฟล์ส่งข้อมูลไปยังดิสก์ ไม่ได้รับประกันว่า cache ภายในอุปกรณ์ทุกชนิดทนไฟดับ ควรถอดดิสก์ด้วย Eject และเก็บสำเนาอีกชุด

เปรียบเทียบจำนวนและขนาดกับสถิติ ณ เวลาสำรองด้วย เพราะการ hash ไฟล์ที่เหลือไม่สามารถบอกได้ว่ามีไฟล์หายไปทั้งไฟล์หรือไม่ ซ้อมกู้คืนและถอดรหัสด้วย client บนเครื่องแยกเพื่อยืนยันว่ามีกุญแจที่ใช้ได้

`problems=0` หมายถึงไฟล์ที่พบผ่านการตรวจ ไม่ได้ยืนยันว่ามีทุกไฟล์ที่มือถือเคยส่ง หรือ server จะเสนอทุก blob ก่อน `PUT` ที่ยืนยันเนื้อหาอีกครั้ง ถ้าพบไฟล์ `.bad` หรือ blob ขนาดศูนย์ ให้เก็บหลักฐานไว้และอัปโหลด blob ที่ถูกต้องจาก client ใหม่ อย่าเปลี่ยนชื่อไฟล์เอง

สำหรับการตรวจ HTTP: `HEAD` บน route แบบ `GET` อื่นก็ตอบเหมือน `GET` แต่ไม่มี body และต้องยืนยันตัวตน (เฉพาะ `GET /v1/health` ไม่ต้องใช้ token)

ถ้าเครื่องดับขณะทำสำเนาหลักฐาน อาจพบ `journal-evidence-*.incomplete` ซึ่งยังไม่ใช่หลักฐานที่สมบูรณ์ การตัด `journal` ทำได้หลังมีไฟล์หลักฐานชื่อจริงที่ซิงก์แล้วเท่านั้น ห้ามเปลี่ยนชื่อไฟล์ `.incomplete` ให้เป็นสำเนาที่สมบูรณ์ server จะเก็บไฟล์ `.incomplete` จากรุ่นเก่าไว้และแจ้งชื่อ ไฟล์ชั่วคราวที่มีชื่อของรุ่นใหม่อยู่ใน `tmp/.ssync-*` เท่านั้น ถ้ามี `journal.tail-*` หรือ `journal.damaged-*` ชนิดที่ต้องใช้ จะเทียบเฉพาะฉบับล่าสุดที่ยาวเท่ากัน ถ้าตรงกันทุกไบต์ จะซิงก์และใช้ไฟล์นั้น ไม่ต้องมีที่ว่างสำหรับสำเนาที่สอง

## Appendix: journal framing (versions 1 and 3)

All integers are unsigned, big endian. Each frame is ASCII `SSJ1`, body length (u32), type (u8), a guard of `floor(body length / 256)` zero bytes, body, then a 32-byte checksum. Every body starts with the 16-byte random journal ID and an 8-byte locator word. Classic format 1 used the absolute frame offset (u64). Newly created journals use format 3. Every new frame, also when appending to an existing format-1 history, has a self-describing locator: `ff 4c 45 4e | body_length:u24 | offset:u8`. Offsets 255 and above use 255 followed immediately by their full u64 value. The length includes the whole body, including any wide offset. The four signature bytes and length are **inside** the digest. Old histories are never rewritten. Do not downgrade the server after writing. The remainder depends on type:

| Type | Fields after ID and offset |
|---|---|
| 0, at offset zero only | format version (u32) |
| 1, record | seq (u64), device length (u8; 0 if absent), device ASCII bytes, raw 16-byte record ID, payload |
| 2, vault | version (u64), raw 32-byte BLAKE3 payload hash (ETag), payload |

Checksum: BLAKE3 keyed with the journal ID repeated twice (32 bytes), over the eight locator bytes as written, type byte and complete body, in that order. This detects damage and misplaced frames, not deliberate forgery by someone with write access. A 2xx for a new record or header follows the complete write, F_FULLFSYNC (macOS) or fdatasync (Linux), and a byte-for-byte read-back of that range. If it differs, no reader is notified and no index entry is published. The server answers 500, stops accepting journal writes, and leaves the bytes in place for restart to judge. No work at shutdown is needed to make a 2xx durable. Start refuses a suffix longer than one maximum frame rather than hunting unboundedly for evidence of a later frame: the writer allows only one unsynced frame, and must truncate and sync a failed append before writing again.

For suffix evidence the checksum uses the ID and offset *written in the candidate*, not the current journal ID or the position where the mark was found. A checked frame anywhere in the suffix forbids automatic cutting. Recovery reports such frames at their physical offsets (`foreign`, `displaced`, `stored_offset` when applicable); it never adds them to the retained prefix.

In the uncertified suffix, a new locator's covered signature and length locate both the frame and its checksum regardless of where the bytes were copied from, either outer framing field, or what follows. For classic data the scanner also reads possible locators directly. The embedded absolute offset locates the start of an in-place frame; the distance to its body gives the guard length and thus at most 256 possible checksum positions. This check needs neither the mark nor the declared length nor an undamaged next frame. At the first byte after the valid prefix, the declared length locates an envelope even if its mark is damaged. Elsewhere, a declared length is tried only at an intact `SSJ1` mark. This restriction does not apply to either locator search. A matching checksum forbids an automatic cut. These are the only candidates: a displaced classic frame away from the boundary with a destroyed mark is not found from its length alone. A checked candidate, including one inside a partial append, forbids a cut. The server also refuses without cutting if the candidates would need more hash input than 64 times the tail length. An ordinary torn encrypted append no longer uses that allowance trying random length words inside the ciphertext. A suffix with many overlapping marked candidates can still exhaust it. The refusal is not evidence that records were lost. Stop sync and follow the recovery procedure above. Recovery counts with one allowance for the entire suffix. Owner-initiated recover saves, syncs and reads back the whole journal before cutting to the certified prefix. Its report says “at least” when it cannot finish counting the frames that will remain only in the evidence copy. Payloads are contiguous and verbatim.
