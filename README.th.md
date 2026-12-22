# SantaSync

> 🌐 **ภาษา:** [English](README.md) | **ภาษาไทย**

[![License: MIT](https://img.shields.io/badge/License-MIT-2563eb.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.90%2B%20(2024)-f97316.svg)](server/Cargo.toml)
[![Platforms](https://img.shields.io/badge/Clients-macOS%20%7C%20Windows%20%7C%20iOS%20%7C%20Android%20%7C%20CLI-10b981.svg)](client/)
[![Server](https://img.shields.io/badge/Server-Linux%20%7C%20macOS%20%7C%20Docker-6366f1.svg)](server/)

> **แพลตฟอร์มซิงก์ไฟล์และคลาวด์ส่วนตัวแบบ Self-Hosted เข้ารหัสต้นทางถึงปลายทาง (Zero-Knowledge End-to-End Encrypted) — รวมเซิร์ฟเวอร์จัดเก็บข้อมูลภาษา Rust ประสิทธิภาพสูงเข้ากับแอปเนทีฟครบทุกแพลตฟอร์มทั้ง macOS, Windows, iOS, Android และ CLI**

**SantaSync** รวมระบบทั้งฝั่งไคลเอนต์ ([`client/`](client/)) และฝั่งเซิร์ฟเวอร์ ([`server/`](server/)) สำหรับจัดเก็บคลังรูปภาพ วิดีโอ และเอกสารส่วนตัวขนาดหลายเทราไบต์ (Multi-TB) ไว้ในคลังโค้ดเดียว โดยยังคงแยกขอบเขตความปลอดภัยระดับ Zero-Knowledge อย่างเคร่งครัด:

- **เข้ารหัสทุกอย่างก่อนออกจากอุปกรณ์ของคุณเสมอ:** ทั้งชื่อไฟล์ โครงสร้างโฟลเดอร์ รูปย่อ (Thumbnail) ข้อมูลกำกับ และชิ้นส่วนไฟล์ถูกเข้ารหัสตั้งแต่บนเครื่องไคลเอนต์ด้วย **XChaCha20-Poly1305**, **Argon2id** และ **BLAKE3**
- **ไม่เก็บข้อมูลไม่เข้ารหัสลงดิสก์ (Zero Plaintext at Rest) ทั้งบนเซิร์ฟเวอร์และในเครื่อง:** เซิร์ฟเวอร์ไม่มีกุญแจใดๆ และเก็บเฉพาะก้อนข้อมูล Ciphertext กับลำดับบันทึกสารบัญแบบ Append-Only เท่านั้น แม้แต่บนเครื่องของผู้ใช้เอง ฐานข้อมูลสารบัญ (**SQLCipher**) และไฟล์แคชก็ถูกเข้ารหัสปิดผนึกไว้ทั้งหมด — เปิดดูโฟลเดอร์ของแอปผ่าน Finder หรือ File Explorer ใดๆ จะไม่เห็นชื่อไฟล์หรือเนื้อหาต้นฉบับแม้แต่ไบต์เดียว

---

## ตัวอย่างหน้าจอการใช้งาน (Client Showcase)

### แอปพลิเคชัน macOS และแถบเมนู (`client/macos/`)
แอป SwiftUI เนทีฟบนแถบเมนู (**Menu Bar**) พร้อมหน้าต่าง **Vault Browser** แบบ 3 คอลัมน์เต็มรูปแบบ (macOS 15+) รองรับปลดล็อกด้วย Touch ID, พรีวิวรูปภาพและสตรีมมีเดียในหน่วยความจำโดยตรง, **ซิงก์โฟลเดอร์สองทางอัตโนมัติ (Two-Way Folder Sync)** พร้อม `.ssyncignore`, **จับคู่อุปกรณ์ด้วย QR Code**, ดูรายการอุปกรณ์ที่เชื่อมต่อพร้อม **เวลาซิงก์ล่าสุด (Last Sync Time)** และสั่งยกเลิกสิทธิ์ทันที, แสดงโควตาพื้นที่เซิร์ฟเวอร์, ถังขยะ (**Trash**) และประวัติเวอร์ชันไฟล์ (**Version History**), ลากวางอัปโหลดพร้อมตรวจสอบไฟล์ซ้ำ, คิวรับส่งข้อมูลถาวร และการเมานต์เข้า Finder (*Folder* หรือ *Network Drive*) ขับเคลื่อนด้วย `ssync-mac-daemon`

![ตัวอย่างแอป SantaSync บน macOS](docs/images/macos-client.png)

### แอปพลิเคชัน Windows, System Tray และไดรฟ์จำลอง WinFsp & Cloud Files API (`client/windows/`)
แอปเดสก์ท็อป **WPF Fluent** เนทีฟ (`SsyncWinApp`, .NET 10) พร้อมไอคอน **System Tray** และหน้าต่าง **Vault Browser** แบบ 3 คอลัมน์ (มุมมองรายการและการ์ดกริด, แถบ Inspector พับเก็บได้, รูปย่อ, จัดกลุ่มตามวัน, **ซิงก์โฟลเดอร์สองทาง (Two-Way Folder Sync)** พร้อม `.ssyncignore`, **จับคู่อุปกรณ์ด้วย QR Code**, ดูรายการอุปกรณ์พร้อม **เวลาซิงก์ล่าสุด (Last Sync Time)** และเพิกถอนสิทธิ์ทันที, แถบโควตาพื้นที่ Vault, ถังขยะ **Trash**, ประวัติไฟล์ที่ถูกลบ และ **Version History**, ลากวางอัปโหลด, ค้นหา, ปักหมุดออฟไลน์, คิวรับส่งข้อมูล และจัดการพื้นที่) ขับเคลื่อนด้วย `ssync-win-daemon` รองรับการเมานต์เข้า Windows Explorer 2 เครื่องยนต์ — ทั้ง **WinFsp** สำหรับไดรฟ์จำลองอ่าน/เขียน (`S:`) หรือโฟลเดอร์ในเครื่อง (โหลด DLL เฉพาะตอนเมานต์ พร้อมชั้นแคชเขียน Overlay, Auto-Flush 800 ms, บังคับ Flush ก่อน Unmount, `FILE_ATTRIBUTE_NOT_CONTENT_INDEXED` และบล็อกไฟล์ขยะของ Explorer / ADS) ควบคู่กับ **Windows Cloud Files API (`CfApi` / `cldapi.dll`)** โหมด Placeholder ใน Explorer แบบไม่ต้องลงไดรเวอร์เสริมที่ดึงรายชื่อโฟลเดอร์และถอดรหัสช่วงไบต์ในหน่วยความจำตามต้องการ — พร้อมปลดล็อกด้วย Windows Hello + DPAPI, สลับหลาย Vault ตามรหัสผ่าน (Password-Routed Vaults), ซ่อนหน้าต่างจากการแคปหน้าจอและ Windows Recall (`WDA_EXCLUDEFROMCAPTURE`), ล้างคลิปบอร์ดอัตโนมัติ, สิทธิ์ SDDL DACL เฉพาะเจ้าของ, ล็อกอัตโนมัติเมื่อพักเครื่อง/ล็อกหน้าจอ/ไม่ใช้งาน และพรีวิวในหน่วยความจำโดยไม่ลงดิสก์ (รูปภาพ, ข้อความ, PDF และวิดีโอ/เสียงผ่าน Media Foundation `IMFByteStream`) ซึ่งล้างหน่วยความจำทันทีเมื่อล็อก

### แอปพลิเคชันมือถือ iOS และ Android (`client/ios/` & `client/android/`)
แอปเนทีฟ **SwiftUI** บน iOS และ **Jetpack Compose Material 3** บน Android ที่เชื่อมต่อแกนกลาง Rust เดียวกันผ่าน UniFFI — รองรับการปลดล็อกด้วยสแกนใบหน้า/ลายนิ้วมือ, ปิดผนึกข้อมูลในเครื่องแบบ Zero-Plaintext, **ไดรฟ์จำลองบน Android (`DocumentsProvider` / SAF)** ให้เปิด/แก้ไขไฟล์ใน Vault ผ่านแอป **Files** และแอปภายนอกได้โดยตรงแบบสตรีมมิงไม่ทิ้งไฟล์ Plaintext, **จับคู่อุปกรณ์ผ่านกล้องสแกน/สร้าง QR Code**, หน้าจัดการอุปกรณ์ที่เชื่อมต่อพร้อมแสดง **เวลาซิงก์ล่าสุด (Last Sync Time)** และเพิกถอนสิทธิ์ทันที, แถบแสดงโควตาเซิร์ฟเวอร์, **ตัวเลือกรูป/วิดีโอและไฟล์ในเครื่องแบบจัดกลุ่มตามวัน** (แตะเลือกทั้งวันได้ในปุ่มเดียว สตรีมผ่าน Unlinked FD แบบไม่แตะดิสก์บน iOS และรองรับอัปโหลด/แชร์ข้ามโปรไฟล์จาก Samsung Secure Folder บน Android), ถังขยะและย้อนเวอร์ชันไฟล์ร่วมกันทุกเครื่อง, ค้นหาชื่อไฟล์ทันที, ปักหมุดโฟลเดอร์ออฟไลน์ไม่จำกัดเพดานขนาด และสตรีมวิดีโอ/เสียงจากหน่วยความจำโดยไม่ทิ้งไฟล์ชั่วคราว

| iOS (`SsyncIOS` — SwiftUI + UniFFI) | Android (`io.acaz.ssync` — Jetpack Compose + UniFFI) |
| :---: | :---: |
| <img src="docs/images/ios-client.png" width="340" alt="ตัวอย่างแอป SantaSync บน iOS" /> | <img src="docs/images/android-client.png" width="340" alt="ตัวอย่างแอป SantaSync บน Android" /> |

### เครื่องมือบรรทัดคำสั่ง CLI (`client/crates/ssync-cli/`)
ไคลเอนต์บรรทัดคำสั่ง `ssync` สำหรับเริ่มต้นสร้าง Vault, **จับคู่และจัดการอุปกรณ์ผ่าน QR** (`ssync devices pair/ls/revoke`, `ssync join --pair`), นำเข้าและกู้คืนข้อมูลขนาดใหญ่แบบขนานและทำต่อได้ (`import` / `get --resume`), **ซิงก์โฟลเดอร์ทั้งแบบทางเดียวและสองทาง** (`ssync sync-folder --two-way` พร้อม `.ssyncignore`), เมานต์ไดรฟ์ FUSE บน Linux (`ssync mount`), จัดการถังขยะและกู้คืนเวอร์ชันย้อนหลัง (`trash` / `versions`), เปลี่ยนรหัสผ่านและหมุนเวียนกุญแจกู้คืนออนไลน์, จัดการ Checkpoint / Garbage Collection และตรวจสอบความถูกต้องของข้อมูลเข้ารหัสเชิงลึกด้วย BLAKE3 (`verify --deep`)

![ตัวอย่างการใช้งาน SantaSync CLI](docs/images/cli-client.png)

---

## คุณสมบัติเด่นของระบบ

### การเข้ารหัสแบบ Zero-Knowledge มาตรฐานสากล
- **อัลกอริทึมมาตรฐานที่ผ่านการพิสูจน์แล้ว:** เข้ารหัสพร้อมยืนยันความถูกต้องด้วย **XChaCha20-Poly1305** (สุ่ม Nonce ขนาด 24 ไบต์จาก OS CSPRNG ใหม่ทุกครั้ง), ยืดความแข็งแรงของรหัสผ่านด้วย **Argon2id** (`v0x13`) และแยกโดเมนกุญแจพร้อมตรวจแฮชความสมบูรณ์ด้วย **BLAKE3**
- **ลำดับชั้นกุญแจแยกตามหน้าที่:** กุญแจหลัก `MK` (สุ่ม 32 ไบต์) ใช้สร้างกุญแจย่อยแยกเฉพาะสำหรับบันทึกสารบัญ (`K_log`), ฐานข้อมูลในเครื่อง (`K_local`), จุดเช็กพอยต์ (`K_checkpoint`) และการยืนยันส่วนหัวของ Vault (`K_header`) ส่วนเนื้อหาไฟล์แต่ละเวอร์ชันใช้กุญแจสุ่มแยกเฉพาะต่อไฟล์ (`FK` 32 ไบต์)
- **เปลี่ยนรหัสผ่านและหมุนเวียนกุญแจกู้คืนออนไลน์:** ห่อหุ้มกุญแจหลัก `MK` ใหม่แบบอะตอมมิก (`ETag` / `If-Match`) เพื่อเปลี่ยนรหัสผ่านหรือออกกุญแจกู้คืนชุดใหม่ (52 ตัวอักษร RFC 4648 Base32) ได้ทันทีโดยไม่ต้องเข้ารหัสข้อมูลเดิมในคลังใหม่
- **ล้างข้อมูลสำคัญในหน่วยความจำ:** ตัวแปรที่ถือกุญแจและบัฟเฟอร์ข้อมูลที่ถอดรหัสแล้วใช้ `zeroize` ล้างค่าทิ้งอัตโนมัติเมื่อเลิกใช้งาน

### สถาปัตยกรรมปิดผนึกข้อมูลในเครื่อง (Zero-Plaintext on Device)
- **ฐานข้อมูลสารบัญ SQLCipher:** ดัชนีรายชื่อไฟล์ สถานะปักหมุด ใบเสร็จการอัปโหลด และบันทึกการกู้คืนไฟล์ ถูกเก็บในฐานข้อมูล SQLCipher (`store.db`, `writer.db`, `restore.db`) ที่ล็อกด้วยกุญแจ `K_local` ซึ่งไม่เคยออกนอกอุปกรณ์
- **สตรีมและพรีวิวมีเดียในหน่วยความจำโดยตรง:** การเปิดดูรูปภาพ PDF ข้อความ เสียง และวิดีโอ จะถอดรหัสเฉพาะช่วงไบต์ที่ใช้งานในหน่วยความจำโดยตรง (พร้อมเพดานจำกัดหน่วยความจำ) ไม่สร้างไฟล์แคช Plaintext ลงดิสก์ และล้างหน่วยความจำทันทีเมื่อล็อก Vault
- **ปักหมุดโฟลเดอร์ออฟไลน์ไม่จำกัดเพดาน & ระบบดูแลพื้นที่ว่าง:** ปักหมุดไฟล์หรือทั้งโฟลเดอร์ย่อยเพื่อเก็บไว้ใช้ออฟไลน์ได้เต็มความจุเครื่อง ระบบ `DownloadGuard` จะล้างเฉพาะแคชที่ไม่ได้ปักหมุดออกอัตโนมัติเมื่อพื้นที่เหลือน้อยกว่าเกณฑ์ที่ตั้งไว้ โดยไม่แตะต้องไฟล์ที่ปักหมุด

### ถังขยะ (Trash) ประวัติไฟล์ที่ถูกลบ และการกู้คืนเวอร์ชันย้อนหลัง
- **ถังขยะเข้ารหัสร่วมกันทุกอุปกรณ์ (Soft-Delete Trash):** การลบไฟล์หรือโฟลเดอร์จะย้ายเข้าถังขยะเข้ารหัส (`/.ssync-trash`) ที่ซิงก์ตรงกันทั้ง macOS, Windows, iOS, Android และ CLI (`ssync trash`) รองรับการกู้คืนกลับโฟลเดอร์เดิม ลบถาวรเฉพาะรายการ หรือล้างถังขยะทั้งหมด (`Empty Trash`)
- **ดูและกู้คืนเวอร์ชันย้อนหลังได้แม้ล้างถังขยะแล้ว:** ปรับจำนวนเวอร์ชันที่แสดงต่อไฟล์ได้ `1–50` เวอร์ชัน (ค่าเริ่มต้น `5`) เปิดพรีวิวหรือส่งออกเวอร์ชันเก่าโดยไม่กระทบไฟล์ปัจจุบัน และกดย้อนเวอร์ชันใดก็ได้กลับมาเป็นเวอร์ชันล่าสุด (**Restore as Head**) รวมถึงค้นหาและกู้คืนไฟล์ที่ถูกล้างออกจากถังขยะไปแล้วจากบันทึก Append-Only Journal (ตราบใดที่เซิร์ฟเวอร์ยังไม่ได้รัน GC เก็บกวาด Blob)
- **เลือกรูป วิดีโอ และไฟล์ในเครื่องแบบจัดกลุ่มตามวันบนมือถือ:** แตะเลือกไฟล์ทั้งวันได้ในครั้งเดียวทั้งบน **iOS** (ดึงข้อมูลจาก PhotoKit ผ่าน Unlinked File Descriptor แบบ Zero-Plaintext พร้อมแบ่งรอบคิวอัตโนมัติเมื่อเลือกหลายสิบหรือหลายร้อยไฟล์) และ **Android** (เลือกผ่าน MediaStore หรือเบราว์เซอร์โฟลเดอร์ในเครื่องโดยตรง พร้อมรองรับการอัปโหลดและแชร์ไฟล์ข้ามโปรไฟล์จาก Samsung Secure Folder)

### ซิงก์โฟลเดอร์สองทาง ไดรฟ์จำลองทุกแพลตฟอร์ม และระบบจัดการอุปกรณ์ด้วย QR
- **ซิงก์โฟลเดอร์สองทางอัตโนมัติ (`Local ↔ Vault`) + `.ssyncignore`:** ประสานการเปลี่ยนแปลงแบบ 3-Way Reconciliation ทั้งบน CLI, macOS และ Windows รองรับกฎกรองไฟล์ `.ssyncignore` ย้ายไฟล์ที่ถูกลบเข้าถังขยะ Vault และสร้างไฟล์คู่ขนาน `.conflict-<device>-<timestamp>` อัตโนมัติเมื่อแก้ชนกันสองเครื่องเพื่อป้องกันข้อมูลสูญหาย 100%
- **ไดรฟ์จำลองเนทีฟครบทั้งเดสก์ท็อปและมือถือ:** รองรับ Finder/NFS & FileProvider บน **macOS**, ระบบเมานต์ 2 เครื่องยนต์บน **Windows** ทั้ง **WinFsp** (ไดรฟ์ `S:` หรือโฟลเดอร์อ่าน/เขียนพร้อม Overlay Auto-Flush 800 ms) และ **Windows Cloud Files API (`CfApi` / `cldapi.dll`)** (Placeholder ดึงข้อมูลตามต้องการโดยไม่ต้องลงไดรเวอร์เสริม), **FUSE** (`ssync mount`) บน **Linux** และ **`DocumentsProvider` (SAF)** บน **Android** โดยสตรีมข้อมูลเข้ารหัสตามช่วงไบต์ที่อ่านจริงโดยไม่ทิ้งไฟล์แคช Plaintext
- **จับคู่อุปกรณ์ด้วย QR Code, เวลาซิงก์ล่าสุด และเพิกถอนสิทธิ์ทันที:** เพิ่มอุปกรณ์ใหม่ด้วยรหัสจับคู่ `ssync://pair?...` แบบใช้ครั้งเดียวอายุสั้น (โดยรหัสผ่านและกุญแจ `MK` ยังคงอยู่เฉพาะฝั่งไคลเอนต์เท่านั้น) ตรวจสอบ **เวลาซิงก์ล่าสุด (`last_sync_at_ms`)** ของแต่ละเครื่อง และสั่งยกเลิกสิทธิ์อุปกรณ์ที่สูญหายได้ทันที (`HTTP 401`)

### เซิร์ฟเวอร์จัดเก็บข้อมูลความเร็วสูงและทนทานต่อระบบดับกลางคัน (`server/`)
- **รองรับหลาย Vault บนเซิร์ฟเวอร์เดียว & โควตาพื้นที่ต่อ Vault:** ให้บริการหลายคลังข้อมูลแยกอิสระบนพอร์ตเดียว (`/vaults/{vault_id}/v1/*` และ `/v2/*` ผ่าน `--vault` หรือ `--vaults-config`) ควบคู่กับ `--data-dir` เดิมได้100% พร้อมกำหนดโควตาพื้นที่ต่อ Vault (`--quota-bytes`, ปฏิเสธเมื่อเกินโควตาด้วย `HTTP 507 Insufficient Storage` และรายงาน `used_bytes / quota_bytes` ให้ทุกแอป)
- **จำลองข้อมูลข้ามเครื่องอัตโนมัติ (Pull-Replication) & สำรองข้อมูลขึ้น S3/R2/B2 แบบ Zero-Knowledge:** ดึงสำเนาข้อมูลเข้ารหัสและบันทึก Journal ไปยังเซิร์ฟเวอร์สำรองอย่างต่อเนื่อง (`ssync-server replicate --follow`) หรือสำรองข้อมูลส่วนเพิ่มแบบเข้ารหัสขึ้น S3 / Cloudflare R2 / Backblaze B2 (`backup-s3`, `restore-s3`, `--s3-backup-config`) ด้วย AWS SigV4 ภาษา Rust ล้วน
- **Append-Only Catalog Journal:** บันทึกลำดับการเปลี่ยนแปลงแบบไบนารีพร้อม Checksum เลื่อนลำดับอย่างอะตอมมิก แจ้งเตือนเครื่องที่ออนไลน์แบบเรียลไทม์ผ่าน Long-Poll และมีคำสั่งกู้คืนข้อมูลส่วนที่สมบูรณ์เมื่อเกิดเหตุฉุกเฉิน (`ssync-server recover`)
- **ระบบเก็บข้อมูลแบบผสม Loose Shards & Pack Storage:** แยกเก็บก้อนไฟล์ขนาดใหญ่ใน 256 Prefix Shards พร้อมรวมกลุ่ม Sync ลงดิสก์ และรวมก้อนข้อมูลขนาดเล็ก (`< 64 KiB`) ลงในไฟล์แพ็กความหนาแน่นสูง (**Pack Storage** ตาม [`server/docs/PACK_STORAGE.md`](server/docs/PACK_STORAGE.md)) พร้อมซ่อมแซมส่วนท้ายไฟล์อัตโนมัติเมื่อเปิดระบบและบีบอัดคืนพื้นที่เบื้องหลัง
- **โปรโตคอล HTTP/2 (`h2c`) และ Batch API (Revision 3):** รองรับทั้ง HTTP/1.1 และ HTTP/2 บนพอร์ตเดียว พร้อมอัปโหลด/ดึงไฟล์ขนาดเล็กแบบกลุ่ม (`POST /v1/blobs/batch`, `POST /v1/blobs/fetch-batch`), ตรวจสอบชิ้นส่วนที่ขาดเมื่อทำต่อ (`POST /v1/blobs/missing`) และการอ่านช่วงไบต์ (`Range`) สำหรับสตรีมวิดีโอทันที
- **Checkpoint, Two-Phase GC และระบบตรวจข้อมูลเสื่อม (Scrub):** รองรับ Checkpoint เข้ารหัสเพื่อซิงก์เครื่องใหม่ได้รวดเร็ว, การเก็บกวาดพื้นที่ 2 ขั้นตอนพร้อมระยะเวลาผ่อนผันและโหมด Managed Store, ระบบ Scrub ตรวจความสมบูรณ์เบื้องหลัง และคำสั่ง `verify` / `compare-copy` แบบออฟไลน์
- **ความปลอดภัยและการควบคุมระดับปฏิบัติการ:** ตรวจสิทธิ์โฟลเดอร์ `0700` และปฏิเสธ Symlink ด้วย `O_NOFOLLOW` (`ssync-ownership`), แยกบทบาทสิทธิ์ Bearer Token ที่โหลดใหม่ได้ทันทีด้วย `SIGHUP`, จำกัดอัตราคำขอและจำนวนอัปโหลดพร้อมกัน (`Retry-After`), บันทึก Audit Log รูปแบบ JSON และแสดงสถิติระบบแบบสด (`--ops-stats`)

---

## โครงสร้างคลังโค้ด (Monorepo Layout)

`client/` และ `server/` แยก Cargo Workspace ออกจากกันโดยไม่มีไลบรารีรันไทม์ร่วมกัน เพื่อรักษามาตรฐาน Zero-Knowledge ตามข้อกำหนดโปรโตคอลใน [`PROTOCOL.md`](client/docs/PROTOCOL.md):

```text
SantaSync/
├── client/                      # เวิร์กสเปซฝั่งไคลเอนต์ (Rust Core, CLI, macOS, Windows, iOS, Android)
│   ├── crates/
│   │   ├── ssync-format/        # รูปแบบข้อมูลเข้ารหัส v1/v2 ลำดับชั้นกุญแจ ชิ้นไฟล์ และบันทึกสารบัญ
│   │   ├── ssync-net/           # ชั้นสื่อสาร HTTP/2 & HTTP/1.1 (rustls) ระบบ Batch และการลองใหม่
│   │   ├── ssync-core/          # สารบัญ SQLCipher เครื่องยนต์ซิงก์ ปักหมุดออฟไลน์ ค้นหาชื่อไฟล์ และ GC
│   │   ├── ssync-writer/        # ไปป์ไลน์หั่นไฟล์ สร้างรูปย่อ ใบเสร็จทำต่อ และจัดการไฟล์ชื่อซ้ำ
│   │   ├── ssync-cli/           # เครื่องมือบรรทัดคำสั่ง `ssync`
│   │   ├── ssync-ffi/           # ตัวเชื่อม UniFFI สำหรับแอปมือถือและเดสก์ท็อป
│   │   ├── ssync-win32/         # ฟังก์ชัน Win32 ระดับระบบ (DACL, เปิดไฟล์ไม่ตาม Symlink/Reparse, ล็อกไฟล์) สำหรับ Windows
│   │   └── ssync-testserver/    # เซิร์ฟเวอร์จำลองในโปรเซสสำหรับชุดทดสอบไคลเอนต์
│   ├── macos/                   # แอป macOS SwiftUI (`SsyncMacApp`) + โปรเซส `ssync-mac-daemon`
│   ├── windows/                 # แอป Windows WPF (`SsyncWinApp`), โปรเซส `ssync-win-daemon` (WinFsp + CfApi) และ `ssync-win-audit`
│   ├── ios/                     # แอป iOS SwiftUI (`SsyncIOSApp`) + แพ็กเกจ `SsyncIOSKit`
│   ├── android/                 # แอป Android Jetpack Compose (`io.acaz.ssync`) + JNI/UniFFI
│   └── docs/                    # เอกสารข้อกำหนดการเข้ารหัส สัญญา API และโปรโตคอล
├── server/                      # เวิร์กสเปซฝั่งเซิร์ฟเวอร์จัดเก็บข้อมูลแบบ Zero-Knowledge
│   ├── crates/
│   │   ├── ssync-server/        # เซิร์ฟเวอร์ HTTP/1.1 & HTTP/2 และคำสั่งดูแล/ตรวจสอบระบบแบบออฟไลน์
│   │   ├── ssync-ownership/     # ไลบรารีตรวจสิทธิ์ความเป็นเจ้าของโฟลเดอร์และป้องกัน Symlink
│   │   ├── ssync-conformance/   # ชุดทดสอบความถูกต้องของโปรโตคอลและความทนทานระดับ HTTP
│   │   └── ssync-storage-q1/    # ชุดทดสอบความถูกต้องของเครื่องยนต์จัดเก็บและ Pack Storage
│   ├── deploy/                  # ไฟล์ Docker Compose สคริปต์สร้าง Token สำรอง ตรวจสอบ และกู้คืนข้อมูล
│   ├── docs/                    # สัญญาฝั่งเซิร์ฟเวอร์ โครงสร้าง Pack Storage และคู่มือผู้ดูแลระบบ
│   └── Dockerfile               # ไฟล์สร้างอิมเมจคอนเทนเนอร์แบบ Multi-Stage สำหรับ Linux
├── docs/images/                 # ภาพตัวอย่างหน้าจอของไคลเอนต์ทุกแพลตฟอร์ม (macOS, iOS, Android, CLI)
└── LICENSE                      # สัญญาอนุญาตใช้งาน MIT License
```

---

## เริ่มต้นใช้งานอย่างรวดเร็ว

### เครื่องมือที่ต้องใช้
- **Rust** `1.90+` (Edition 2024) ติดตั้งผ่าน `rustup`
- **คอนเทนเนอร์เซิร์ฟเวอร์ (ทางเลือก):** Docker พร้อม Compose v2
- **macOS Client:** macOS 15+, Xcode 16+ (Swift 6)
- **Windows Client:** Windows 10/11, .NET 10 SDK และ Rust toolchain โดย [WinFsp](https://winfsp.dev/) เป็นทางเลือกเสริม (ใช้เฉพาะเมื่อต้องการเมานต์ไดรฟ์/โฟลเดอร์อ่าน-เขียนโหมด `drive` / `folder` ส่วนโหมด Cloud Files `cfapi` ใช้ `cldapi.dll` ที่มากับ Windows และหน้าต่าง Vault Browser / Folder Sync ใช้งานได้โดยไม่ต้องลงไดรเวอร์)
- **iOS Client:** Xcode 16+ พร้อม iOS SDK และ Rust targets (`aarch64-apple-ios`, `aarch64-apple-ios-sim`)
- **Android Client:** JDK 17+, Android SDK/NDK (API 29+), `cargo-ndk` และ Rust Android targets

### 1. รันเซิร์ฟเวอร์จัดเก็บข้อมูล (`server/`)

**รันไบนารีโดยตรง:**

```sh
cd server
cargo build --release --locked -p ssync-server

mkdir -p -m 0700 ./ssync-data ./ssync-etc
./deploy/gen-token.sh > ./ssync-etc/tokens
chmod 0600 ./ssync-etc/tokens

./target/release/ssync-server \
  --data-dir ./ssync-data \
  --listen 127.0.0.1:8787 \
  --tokens-file ./ssync-etc/tokens \
  --enable-checkpoint \
  --enable-limits \
  --ops-stats
```

**หรือรันด้วย Docker Compose:**

```sh
cd server
cp deploy/.env.example deploy/.env
docker compose -f deploy/compose.yaml up -d --build
```

### 2. สร้าง Vault และซิงก์ข้อมูลผ่าน CLI (`client/crates/ssync-cli/`)

```sh
cd client
cargo build --release -p ssync-cli

# สร้าง Vault ใหม่ (เก็บรักษากุญแจกู้คืน 52 ตัวอักษรที่แสดงขึ้นมาไว้ในที่ปลอดภัย)
./target/release/ssync --state ~/.ssync init \
  --server https://vault.example.com \
  --token-file ../server/ssync-etc/tokens

# นำเข้าไฟล์แบบขนาน ซิงก์สารบัญ ดูรายชื่อไฟล์ และตรวจสอบความถูกต้องของข้อมูลเข้ารหัส
./target/release/ssync import ./Photos --to /Photos --jobs 16
./target/release/ssync sync
./target/release/ssync ls -l /Photos
./target/release/ssync verify --deep
```

### 3. สร้างแอปพลิเคชันบน macOS, Windows, iOS และ Android (`client/`)

```sh
# สร้างชุดแอป macOS Menu Bar + Vault Browser (client/macos/build/SsyncMac.app)
cd client && ./macos/scripts/build-app.sh && open ./macos/build/SsyncMac.app

# สร้างโปรเซส Windows daemon (`ssync-win-daemon`) และแอป WPF Fluent พร้อมชุดทดสอบ
cd client && cargo build --release --manifest-path windows/Cargo.toml -p ssync-win-daemon
dotnet build windows/SsyncWinApp/SsyncWinApp.sln && dotnet test windows/SsyncWinApp/tests/SsyncWinCore.Tests/SsyncWinCore.Tests.csproj

# สร้าง XCFramework ฝั่ง iOS และสร้างโปรเจกต์ Xcode
cd client && ./ios/scripts/build-ios-libs.sh && python3 ./ios/scripts/generate-xcodeproj.py

# สร้างไลบรารีเนทีฟ Android พร้อมคอมไพล์ Debug APK และรันชุดทดสอบ
cd client && ./scripts/build-android-libs.sh
cd android && ./gradlew :app:assembleDebug :app:testDebugUnitTest
```

---

## สารบัญเอกสารทางเทคนิค

| ส่วนระบบ | เอกสาร | คำอธิบาย |
|---|---|---|
| **ภาพรวมไคลเอนต์** | [`client/README.md`](client/README.md) · [ภาษาไทย](client/README.th.md) | คู่มือเวิร์กสเปซไคลเอนต์ โครงสร้างไลบรารี และวิธีคอมไพล์แต่ละแพลตฟอร์ม |
| **ภาพรวมเซิร์ฟเวอร์** | [`server/README.md`](server/README.md) · [ภาษาไทย](server/README.th.md) | คู่มือเวิร์กสเปซเซิร์ฟเวอร์ ตารางพารามิเตอร์ CLI และคำสั่งดูแลระบบ |
| **โปรโตคอล HTTP** | [`client/docs/PROTOCOL.md`](client/docs/PROTOCOL.md) | ข้อกำหนดสัญญา HTTP/1.1 & HTTP/2 ระหว่างไคลเอนต์และเซิร์ฟเวอร์ |
| **รูปแบบเข้ารหัส** | [`client/docs/FORMAT.md`](client/docs/FORMAT.md) | ลำดับชั้นกุญแจ โครงสร้าง XChaCha20-Poly1305 ส่วนหัว ชิ้นไฟล์ และส่วนขยาย v2 |
| **สัญญา API ไคลเอนต์** | [`client/docs/CLIENT_API.md`](client/docs/CLIENT_API.md) | รอยต่อระหว่างแกน Rust กับแอป กฎ SQLCipher และตารางเวลาการซิงก์ |
| **macOS** | [`client/macos/README.md`](client/macos/README.md) | สถาปัตยกรรมแอป macOS และข้อกำหนด JSON-RPC ทั้ง 67 เมธอดของ `ssync-mac-daemon` |
| **Windows** | [`client/windows/README.md`](client/windows/README.md) | สถาปัตยกรรมการเมานต์ไดรฟ์บน Windows ทั้ง 2 เครื่องยนต์ (WinFsp Drive/Folder & Cloud Files API `cldapi.dll`) ระบบป้องกันหน้าจอ และวิธีคอมไพล์ |
| **iOS** | [`client/ios/README.md`](client/ios/README.md) | สถาปัตยกรรมแอป iOS การตรวจ Zero-Plaintext Container และ Data Protection |
| **Android** | [`client/android/README.md`](client/android/README.md) | ขั้นตอนคอมไพล์เนทีฟ Android ระบบส่งออกไฟล์ SAF และเพดานหน่วยความจำ |
| **สัญญาเซิร์ฟเวอร์** | [`server/docs/SERVER_CONTRACT.md`](server/docs/SERVER_CONTRACT.md) | กฎความทนทานของข้อมูล ความสอดคล้องเมื่อระบบดับกลางคัน และการรับคำขอ |
| **Pack Storage** | [`server/docs/PACK_STORAGE.md`](server/docs/PACK_STORAGE.md) | โครงสร้างไฟล์แพ็กสำหรับไฟล์เล็ก การกู้คืนส่วนท้ายไฟล์ และการบีบอัดคืนพื้นที่ |
| **คู่มือติดตั้งจริง** | [`server/docs/DEPLOY.md`](server/docs/DEPLOY.md) | ขั้นตอนติดตั้ง สำรองข้อมูล ตรวจสอบ และกู้คืนระบบสำหรับผู้ดูแลเซิร์ฟเวอร์ |

---

## สัญญาอนุญาต (License)

เผยแพร่ภายใต้สัญญาอนุญาต [MIT License](LICENSE)
