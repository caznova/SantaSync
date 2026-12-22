# sSync Server

[English](README.md) | **ภาษาไทย** · [← กลับหน้าหลัก SantaSync](../README.th.md)

> **เซิร์ฟเวอร์จัดเก็บข้อมูลเข้ารหัสแบบ Zero-Knowledge และบันทึกการเปลี่ยนแปลง Append-Only Journal ประสิทธิภาพสูง เขียนด้วยภาษา Rust สำหรับระบบซิงก์ไฟล์และคลาวด์ส่วนตัวแบบ Self-Hosted**

`server/` คือระบบจัดเก็บข้อมูลเบื้องหลังของ **SantaSync** ที่ออกแบบมาเพื่อรองรับคลังไฟล์เข้ารหัสขนาดใหญ่และข้อมูลหลายเทราไบต์ (Multi-TB) บนเครื่องเซิร์ฟเวอร์ Linux หรือ macOS ของคุณเอง เซิร์ฟเวอร์ทำงานกับก้อนข้อมูลที่เข้ารหัสมาแล้ว (Opaque Ciphertext Blobs) และลำดับบันทึกสารบัญแบบเพิ่มต่อท้ายอย่างเดียว (Append-Only Journal) เท่านั้น — ไม่มีกุญแจเข้ารหัส ไม่มีการถอดรหัสใดๆ บนเซิร์ฟเวอร์ และไม่สามารถอ่านชื่อไฟล์ โครงสร้างโฟลเดอร์ ข้อมูลกำกับ หรือเนื้อหาไฟล์ได้เลย แม้ในกรณีที่ดิสก์หรือไฟล์สำรองของเซิร์ฟเวอร์รั่วไหลทั้งหมด

กระบวนการเข้ารหัส การสร้างกุญแจ การหั่นไฟล์ การทำดัชนีค้นหา และส่วนติดต่อผู้ใช้ทั้งหมดแยกอยู่ในเวิร์กสเปซ [`../client/`](../client/) โดยทั้งสองเวิร์กสเปซไม่มีการแชร์โค้ดรันไทม์ร่วมกัน และสื่อสารกันผ่านข้อกำหนด HTTP API ใน [`docs/PROTOCOL.md`](docs/PROTOCOL.md) เท่านั้น

---

## จุดเด่นและความสามารถหลัก

### 1. สถาปัตยกรรม Zero-Knowledge อย่างเคร่งครัด
- **เก็บเฉพาะข้อมูลปิดผนึก (Blind Ciphertext Storage):** เซิร์ฟเวอร์จัดเก็บข้อมูลเพียง 3 ส่วนที่ไม่สามารถถอดความหมายได้เอง ได้แก่ ส่วนหัวของ Vault (`ETag` / `If-Match` ป้องกันการเขียนทับชนกัน), ลำดับบันทึกการเปลี่ยนแปลงของสารบัญที่เข้ารหัสแล้ว และก้อนข้อมูล Ciphertext Blobs
- **แยกคลังโค้ดชัดเจน 100%:** ไม่ใช้ไลบรารีร่วมกับ `sSync-client` และตรวจสอบความเข้ากันได้ของโปรโตคอลด้วยชุดทดสอบมาตรฐานอิสระ (`crates/ssync-conformance`) ตามสัญญาใน [`docs/PROTOCOL.md`](docs/PROTOCOL.md) และ [`docs/SERVER_CONTRACT.md`](docs/SERVER_CONTRACT.md)

### 2. เครื่องยนต์จัดเก็บข้อมูลทนทานต่อไฟดับและโปรเซสดับกลางคัน
- **บันทึกสารบัญแบบ Append-Only Journal:** จัดเก็บลำดับการเปลี่ยนแปลงพร้อมค่าตรวจสอบความถูกต้อง (Checksum & Framing) เลื่อนลำดับแบบอะตอมมิก รองรับ Long-Poll แจ้งเตือนอุปกรณ์ที่เชื่อมต่อแบบเรียลไทม์ และมีคำสั่งกู้คืนข้อมูลส่วนที่สมบูรณ์อัตโนมัติ (`ssync-server recover`)
- **ระบบเก็บไฟล์แบบผสม (256-Shard Loose Store & Micro-Blob Pack Storage):** แยกเก็บก้อนข้อมูลขนาดใหญ่ลงโฟลเดอร์ย่อย 256 Shards พร้อมระบบรวมกลุ่ม Sync ลงดิสก์ และจัดเก็บก้อนข้อมูลขนาดเล็ก (`< 64 KiB`) รวมในไฟล์แพ็กความหนาแน่นสูง (**Pack Storage** ตาม [`docs/PACK_STORAGE.md`](docs/PACK_STORAGE.md)) เพื่อลดภาระของระบบไฟล์ พร้อมระบบซ่อมแซมส่วนท้ายไฟล์เมื่อดับกลางคันและบีบอัดคืนพื้นที่เบื้องหลัง

### 3. โปรโตคอล HTTP/2 และการรับส่งข้อมูลแบบกลุ่มความเร็วสูง (Protocol Revision 3)
- **รองรับทั้ง HTTP/1.1 และ `h2c` บนพอร์ตเดียว:** ปรับแต่งขนาดหน้าต่างข้อมูล (Flow-Control Windows) มีระบบป้องกันการเชื่อมต่อค้าง/Slowloris และจำกัดการอ่านข้อมูลส่วนเกินหลังปฏิเสธคำขอ
- **รองรับ Batch API และการสตรีมตามช่วงไบต์:** รองรับการอัปโหลดและดึงไฟล์ขนาดเล็กหลายก้อนในคำขอเดียว (`POST /v1/blobs/batch`, `POST /v1/blobs/fetch-batch`), ตรวจสอบเฉพาะชิ้นส่วนที่ยังขาดเมื่อทำต่อ (`POST /v1/blobs/missing`) และการอ่านข้อมูลแบบ `Range` เพื่อสตรีมวิดีโอหรือเสียงได้ทันที

### 4. ระบบ Checkpoint, การเก็บกวาดพื้นที่ 2 ขั้นตอน (GC) และการตรวจสอบข้อมูลเสื่อม (Scrub)
- **ซิงก์เครื่องใหม่รวดเร็วด้วย Encrypted Checkpoint:** รองรับส่วนขยาย `--enable-checkpoint` เพื่อให้อุปกรณ์เครื่องใหม่เริ่มต้นซิงก์คลังไฟล์ขนาดใหญ่จากจุดเช็กพอยต์ที่เข้ารหัสไว้โดยไม่ต้องย้อนอ่านบันทึกตั้งแต่ลำดับที่ `0`
- **เก็บกวาดข้อมูลที่ไม่ใช้แล้วอย่างปลอดภัย (Two-Phase GC & Managed Store):** แยกขั้นตอนวางแผนและรอระยะเวลาผ่อนผันก่อนลบจริง (`--enable-gc`, `--enable-gc-sweep`) รวมถึงโหมด Managed Store (`--enable-managed`) เพื่อป้องกันไม่ให้ลบชิ้นส่วนของไฟล์ที่อุปกรณ์อื่นกำลังอัปโหลดค้างอยู่
- **ตรวจสอบความสมบูรณ์ของข้อมูลต่อเนื่อง:** มีระบบ Scrub ตรวจหาข้อมูลเสียหายบนดิสก์เป็นระยะในเบื้องหลัง พร้อมคำสั่งตรวจสอบแบบออฟไลน์ `verify` และ `compare-copy` สำหรับตรวจความถูกต้องของชุดสำรองข้อมูล

### 5. ความปลอดภัยระดับปฏิบัติการ การแยกสิทธิ์ Token และข้อมูลสถิติระบบ
- **บังคับสิทธิ์ความเป็นเจ้าของไฟล์อย่างรัดกุม (`ssync-ownership`):** ตรวจสอบสิทธิ์โฟลเดอร์ข้อมูล `0700` ปฏิเสธ Symlink ด้วย `openat(..., O_NOFOLLOW)` และบังคับให้ไฟล์เก็บ Token มีสิทธิ์รัดกุม (`0600`/`0400`) เท่านั้น
- **แยกบทบาท Token และโหลดค่าใหม่โดยไม่ต้องหยุดระบบ:** รองรับไฟล์ข้อมูลรับรองแบบระบุชื่อและสิทธิ์แยกตามหน้าที่ (อ่าน-เขียน, อ่านอย่างเดียว, ผู้สร้าง Checkpoint, ผู้ดูแล GC) เปรียบเทียบค่าแบบเวลาคงที่ (`subtle`) และสั่งโหลดสิทธิ์ใหม่ได้ทันทีผ่านสัญญาณ `SIGHUP`
- **จำกัดอัตราคำขอและติดตามสถานะเซิร์ฟเวอร์:** รองรับการจำกัดอัตราคำขอแบบ Token Bucket, จำกัดจำนวนอัปโหลดพร้อมกันพร้อมส่ง `Retry-After`, เตือนและปกป้องเมื่อพื้นที่ดิสก์เหลือน้อย (`--enable-limits`), บันทึกเหตุการณ์รูปแบบ JSON (`--audit-json`) และเปิดดูสถิติเชิงปฏิบัติการ (`--ops-stats`)

### 6. หลาย Vault, จัดการอุปกรณ์ และสำเนานอกเครื่อง (ต้องเปิดใช้เอง)
- **Multi-Vault และโควตา:** แต่ละ Vault ใต้ `/vaults/<id>/` แยกข้อมูล Token และโควตาของตัวเอง
- **จัดการอุปกรณ์:** รหัสจับคู่ใช้ครั้งเดียว Token รายอุปกรณ์ เวลา Sync ล่าสุด และเพิกถอนสิทธิ์ได้ทันที
- **Replication และสำรอง S3/R2:** ดึงสำเนาแบบ Zero-Knowledge และสำรอง/กู้คืนแบบ Incremental

---

## ภาพรวมระบบทั้งสองคลังโค้ด

| คลังโค้ด | หน้าที่ในระบบ |
|---|---|
| **[`server/`](README.th.md)** *(เวิร์กสเปซนี้)* | เซิร์ฟเวอร์ HTTP/1.1 & HTTP/2 แบบ Zero-Knowledge เขียนด้วย Rust จัดการ Append-Only Journal, Loose/Pack Blob Storage, ชุดทดสอบมาตรฐาน และสคริปต์ติดตั้ง/สำรองข้อมูล |
| **[`../client/`](../client/README.th.md)** | แกนกลางการเข้ารหัสฝั่งไคลเอนต์ (XChaCha20-Poly1305, Argon2id, BLAKE3, SQLCipher), เครื่องมือ `ssync` CLI และแอปเนทีฟสำหรับ **macOS**, **Windows**, **iOS** และ **Android** |

---

## โครงสร้างคลังโค้ด

```text
sSync-server/
├── crates/
│   ├── ssync-server/        # เซิร์ฟเวอร์จัดเก็บข้อมูลหลัก และคำสั่งดูแลรักษา/ตรวจสอบข้อมูลแบบออฟไลน์
│   ├── ssync-ownership/     # ไลบรารีตรวจสอบความเป็นเจ้าของโฟลเดอร์ สิทธิ์ไฟล์ และการป้องกัน Symlink
│   ├── ssync-conformance/   # ชุดทดสอบความถูกต้องของโปรโตคอลและความทนทานระดับสัญญา HTTP
│   └── ssync-storage-q1/    # ชุดทดสอบความถูกต้องของเครื่องยนต์จัดเก็บข้อมูลและประสิทธิภาพ Pack Storage
├── deploy/                  # ไฟล์ Docker Compose สคริปต์สร้าง Token สำรองข้อมูล ตรวจสอบ และกู้คืนระบบ
├── docs/                    # เอกสารโปรโตคอล สัญญาฝั่งเซิร์ฟเวอร์ โครงสร้าง Pack Storage และคู่มือผู้ดูแลระบบ
└── Dockerfile               # ไฟล์สร้างอิมเมจคอนเทนเนอร์แบบ Multi-Stage สำหรับใช้งานจริงบน Linux
```

---

## เริ่มต้นใช้งานอย่างรวดเร็ว

### เครื่องมือที่ต้องใช้
- **Rust** `1.90+` (Edition 2024) ผ่าน `rustup` หรือ **Docker** พร้อม Compose v2

### 1. คอมไพล์และรันบนเครื่องโดยตรง

```sh
# คอมไพล์ไบนารีโหมด Release
cargo build --release --locked -p ssync-server

# สร้างโฟลเดอร์ข้อมูลสิทธิ์ 0700 และสร้างไฟล์ Bearer Token
mkdir -p -m 0700 ./ssync-data ./ssync-etc
./deploy/gen-token.sh > ./ssync-etc/tokens
chmod 0600 ./ssync-etc/tokens

# รันเซิร์ฟเวอร์ (สำหรับการเข้าถึงจากภายนอก แนะนำให้รันหลังเครือข่ายส่วนตัว VPN/LAN หรือ TLS Reverse Proxy)
./target/release/ssync-server \
  --data-dir ./ssync-data \
  --listen 127.0.0.1:8787 \
  --tokens-file ./ssync-etc/tokens \
  --enable-checkpoint \
  --enable-limits \
  --ops-stats
```

ตรวจสอบสถานะการทำงานของเซิร์ฟเวอร์:

```sh
curl -sS http://127.0.0.1:8787/v1/health
```

### 2. รันผ่าน Docker Compose

```sh
cp deploy/.env.example deploy/.env
# แก้ไขค่าพาธข้อมูลและพอร์ตใน deploy/.env ตามต้องการ
docker compose -f deploy/compose.yaml up -d --build
```

### 3. การตรวจสอบความถูกต้อง สำรองข้อมูล และกู้คืนระบบ

```sh
# ตรวจสอบความสมบูรณ์ของ Journal และ Blob ทั้งหมดแบบออฟไลน์ (ขณะหยุดเซิร์ฟเวอร์)
./target/release/ssync-server verify --source-stopped --data-dir ./ssync-data

# เปรียบเทียบข้อมูลสำรองกับโฟลเดอร์ต้นฉบับแบบล็อกต้นทาง
./target/release/ssync-server compare-copy ./ssync-data ./ssync-backup

# ยืนยันความพร้อมของโฟลเดอร์ที่กู้คืนก่อนเปิดให้บริการอีกครั้ง
./target/release/ssync-server finish-restore --data-dir ./ssync-restored

# กู้คืนเฉพาะส่วนบันทึกที่สมบูรณ์ของ Journal หลังเกิดความเสียหายฉุกเฉิน
./target/release/ssync-server recover --data-dir ./ssync-data
```

### 4. Vault แบบตั้งชื่อ, Replication และสำรอง S3

```json
{ "vaults": [ { "id": "work", "data_dir": "/srv/ssync/work", "quota_bytes": 1073741824,
  "tokens_file": "/etc/ssync/work.tokens", "enable_devices": true, "enable_replication": true } ] }
```

ตัวเลือกราย Vault ที่ไม่ระบุจะใช้ค่าจากพารามิเตอร์หลัก ยกเว้นโควตา ส่งไฟล์นี้ด้วย `--vaults-config`

```sh
# ดึงสำเนาที่ตรวจสอบแล้ว (Vault แบบตั้งชื่อใช้ https://host/vaults/<id>)
ssync-server replicate --from https://host --token-file ./token --data-dir ./replica --follow

# สำรองไป S3/R2 แบบ Incremental ขณะหยุดเซิร์ฟเวอร์ และกู้คืนลงโฟลเดอร์ว่าง
ssync-server backup-s3 --source-stopped --data-dir ./ssync-data --s3-config ./s3.json
ssync-server restore-s3 --data-dir ./ssync-restored --s3-config ./s3.json
```

ไฟล์ตั้งค่า S3 เป็น JSON ส่วนตัว (`0600`): `endpoint`, `region`, `bucket`, `access_key_id`, `secret_access_key` และตัวเลือก `prefix`, `path_style`, `ca_file` — ทะเบียนอุปกรณ์ไม่ถูก replicate หรือสำรอง

---

## ตารางพารามิเตอร์และตัวแปรสภาพแวดล้อม

| พารามิเตอร์ CLI | ตัวแปรสภาพแวดล้อม (Env) | คำอธิบาย |
|---|---|---|
| `--data-dir <PATH>` | `SSYNC_DATA_DIR` | โฟลเดอร์เก็บข้อมูลหลักของเซิร์ฟเวอร์ สิทธิ์ `0700` *(จำเป็นเมื่อไม่มี Vault แบบตั้งชื่อ)* |
| `--vault <id>=<PATH>[:quota=<bytes>]` | `SSYNC_VAULT` | Vault แบบตั้งชื่อ ให้บริการที่ `/vaults/<id>` (ระบุซ้ำได้) |
| `--vaults-config <PATH>` | `SSYNC_VAULTS_CONFIG` | ไฟล์ JSON ส่วนตัว (`0600`) กำหนด Vault แบบตั้งชื่อและตัวเลือกราย Vault |
| `--quota-bytes <N>` | `SSYNC_QUOTA_BYTES` | โควตาของ Vault ที่ `--data-dir` (เกินแล้วตอบ `507`) |
| `--enable-devices` | `SSYNC_ENABLE_DEVICES` | จับคู่อุปกรณ์ เวลา Sync ล่าสุด และเพิกถอนสิทธิ์ (`/v1/devices`) |
| `--enable-replication` | `SSYNC_ENABLE_REPLICATION` | เปิด `/v1/replication/*` สำหรับคำสั่ง `replicate` |
| `--s3-backup-config <PATH>` | `SSYNC_S3_BACKUP_CONFIG` | สำรองไป S3/R2 เบื้องหลัง เฉพาะ Vault ที่ `--data-dir` |
| `--listen <ADDR>` | `SSYNC_LISTEN` | ที่อยู่และพอร์ตที่เปิดรับการเชื่อมต่อ (ค่าเริ่มต้น: `127.0.0.1:8787`) |
| `--tokens-file <PATH>` | `SSYNC_TOKENS_FILE` | ไฟล์รายชื่อ Bearer Token สิทธิ์ `0600` (ใช้แยกกับ `--named-tokens-file`) |
| `--named-tokens-file <PATH>` | `SSYNC_NAMED_TOKENS_FILE` | ไฟล์ข้อมูลรับรองแบบแยกชื่อและบทบาทสิทธิ์ (โหลดใหม่ด้วย `SIGHUP` ได้) |
| `--enable-checkpoint` | `SSYNC_ENABLE_CHECKPOINT` | เปิดใช้งาน API จัดเก็บจุดเช็กพอยต์ที่เข้ารหัส |
| `--checkpoint-publishers-file <PATH>` | `SSYNC_CHECKPOINT_PUBLISHERS_FILE` | ไฟล์ระบุรายการ Token ที่ได้รับอนุญาตให้อัปโหลด Checkpoint |
| `--enable-gc` | `SSYNC_ENABLE_GC` | เปิดใช้งาน API วางแผนเก็บกวาดข้อมูลที่ไม่ใช้แล้ว (GC Plan) |
| `--enable-gc-sweep` | `SSYNC_ENABLE_GC_SWEEP` | เปิดใช้งานการลบข้อมูลจริงตามแผน GC ที่พ้นระยะผ่อนผันแล้ว |
| `--gc-operators-file <PATH>` | `SSYNC_GC_OPERATORS_FILE` | ไฟล์ระบุรายการ Token ที่ได้รับอนุญาตให้สั่งงาน GC |
| `--managed-store` / `--enable-managed` | `SSYNC_MANAGED_STORE` / `SSYNC_ENABLE_MANAGED` | เปิดโหมดพื้นที่จัดเก็บรูปแบบ Managed (`init-managed`) พร้อมระบบจองและเก็บกวาดแบบปิดผนึก |
| `--enable-limits` | `SSYNC_ENABLE_LIMITS` | เปิดระบบจำกัดอัตราคำขอ จำกัดอัปโหลดพร้อมกัน และตรวจระดับพื้นที่ว่างดิสก์ |
| `--ops-config <PATH>` | `SSYNC_OPS_CONFIG` | พาธไฟล์ตั้งค่าเพดานการทำงานและรอบการตรวจ Scrub |
| `--ops-stats` | `SSYNC_OPS_STATS` | เปิดแสดงตัวเลขสถิติเชิงปฏิบัติการผ่าน API สถานะเซิร์ฟเวอร์ |
| `--audit-json` | `SSYNC_AUDIT_JSON` | บันทึกเหตุการณ์ความปลอดภัยและการทำงานในรูปแบบ JSON |

---

## เอกสารทางเทคนิค

| เอกสาร | คำอธิบาย |
|---|---|
| [`docs/PROTOCOL.md`](docs/PROTOCOL.md) | ข้อกำหนด HTTP API มาตรฐานที่ใช้ร่วมกับ `sSync-client` |
| [`docs/SERVER_CONTRACT.md`](docs/SERVER_CONTRACT.md) | สัญญาความทนทานของข้อมูล กฎความสอดคล้องเมื่อระบบดับกลางคัน และการควบคุมคำขอ |
| [`docs/PACK_STORAGE.md`](docs/PACK_STORAGE.md) | โครงสร้างไฟล์ Pack Storage กฎการกู้คืนส่วนท้ายไฟล์ และการบีบอัดคืนพื้นที่เบื้องหลัง |
| [`docs/DEPLOY.md`](docs/DEPLOY.md) | คู่มือผู้ดูแลระบบสำหรับขั้นตอนติดตั้ง โครงสร้าง Journal การสำรอง ตรวจสอบ และกู้คืนข้อมูล |
| [`docs/DEPLOYMENT.md`](docs/DEPLOYMENT.md) | บันทึกรายละเอียดพารามิเตอร์ พฤติกรรมแยกตามระบบปฏิบัติการ และการป้องกันไฟล์ข้อมูลรับรอง |

---

## เวิร์กสเปซที่เกี่ยวข้อง & สัญญาอนุญาต

- **[`../client/`](../client/README.th.md)** — แกนกลางการเข้ารหัสภาษา Rust, เครื่องมือ `ssync` CLI และแอปพลิเคชันสำหรับ macOS, Windows, iOS และ Android
- **สัญญาอนุญาต:** [MIT License](../LICENSE)
