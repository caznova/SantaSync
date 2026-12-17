// Generate answers.json from FORMAT.md, without ssync-format or any Rust code.
// With the PHC reference argon2 CLI (release 20190702) on PATH, in a scratch directory:
// npm install --ignore-scripts --no-save @noble/hashes@2.0.1 @noble/ciphers@2.0.1 @scure/base@2.0.0
// Copy this script there, then: node generate.mjs > answers.json
import { execFileSync } from 'node:child_process';
import { blake3 } from '@noble/hashes/blake3.js';
import { xchacha20poly1305 } from '@noble/ciphers/chacha.js';
import { base32nopad } from '@scure/base';

const seq = (start, n) => Buffer.from(Array.from({ length: n }, (_, i) => start + i));
const text = s => Buffer.from(s, 'utf8');
const hex = b => Buffer.from(b).toString('hex');
const cat = (...xs) => Buffer.concat(xs);
const be32 = n => { const b = Buffer.alloc(4); b.writeUInt32BE(n); return b; };
const be64 = n => { const b = Buffer.alloc(8); b.writeBigUInt64BE(n); return b; };
const derive = (key, context) => blake3(key, { context: text(context) });
const seal = (key, nonce, aad, plain) => xchacha20poly1305(key, nonce, aad).encrypt(plain);
const frame = (key, nonce, aad, plain) => cat(Buffer.of(1), nonce, seal(key, nonce, aad, plain));

const mk = seq(0, 32), rk = seq(32, 32), fk = seq(64, 32);
const vault = seq(96, 16), record = seq(112, 16);
const logKey = derive(mk, 'sSync v1 log record key');
const headerKey = derive(mk, 'sSync v1 header check key');
const recoveryKek = derive(rk, 'sSync v1 recovery kek');
const password = ' p4 cafe\u0301 '.normalize('NFC');
const salt = 'sSync-v1-vectors', m = 16403, t = 2;
const passwordKeys = [2, 3, 4].map(p => execFileSync('argon2', [
    salt, '-id', '-v', '13', '-k', String(m), '-t', String(t), '-p', String(p), '-l', '32', '-r',
], { input: text(password), encoding: 'utf8' }).trim());
const pn = seq(128, 24), rn = seq(152, 24);
const pwCt = seal(Buffer.from(passwordKeys[2], 'hex'), pn, cat(text('sSync v1 wrap password'), vault), mk);
const rkCt = seal(recoveryKek, rn, cat(text('sSync v1 wrap recovery'), vault), mk);
const check = blake3(cat(vault, be32(m), be32(t), be32(4), text(salt), pn, pwCt, rn, rkCt), { key: headerKey });
const header = {
    format: 'ssync-vault', version: 1, vault_id: hex(vault),
    kdf: { alg: 'argon2id', version: 19, m_kib: m, t, p: 4, salt: hex(text(salt)) },
    wrap_password: { nonce: hex(pn), ct: hex(pwCt) },
    wrap_recovery: { nonce: hex(rn), ct: hex(rkCt) },
    check: hex(check),
};
const index = 0x10203n, chunkPlain = Buffer.of(0xfe, 0xab, 0xcd);
const size = index * (4n << 20n) + BigInt(chunkPlain.length);
const chunk = frame(fk, seq(176, 24), cat(text('sSync v1 chunk'), be64(index), be64(size)), chunkPlain);
// Protobuf: field 1 (16-byte device id), field 2 (varint device_counter=300).
const recordPlain = cat(Buffer.of(0x0a, 0x10), seq(16, 16), Buffer.of(0x10, 0xac, 0x02));
console.log(JSON.stringify({
    password_keys: passwordKeys, header,
    log_key: hex(logKey), local_key: hex(derive(mk, 'sSync v1 local store key')),
    header_key: hex(headerKey), recovery_kek: hex(recoveryKek),
    recovery_text: base32nopad.encode(rk).match(/.{4}/g).join('-'),
    conflict_id: hex(blake3(cat(text('sSync v1 conflict'), record, be64(0x0102030405060708n))).slice(0, 16)),
    chunk: hex(chunk), chunk_id: hex(blake3(chunk)), content_hash: hex(blake3(chunkPlain)),
    thumb: hex(frame(fk, seq(200, 24), text('sSync v1 thumb'), Buffer.of(0xff, 0xd8, 0xff, 0xd9))),
    record: hex(frame(logKey, seq(224, 24), cat(text('sSync v1 log record'), vault, record), recordPlain)),
}, null, 2));
