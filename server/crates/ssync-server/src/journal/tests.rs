use super::*;
use tempfile::tempfile;

fn fixture() -> (File, Vec<u8>, Vec<usize>) {
    let id = [0x91; 16];
    let file = tempfile().unwrap();
    let mut bytes = encode(&id, 0, HEADER, &[&1u32.to_be_bytes()]);
    let mut bounds = vec![bytes.len()];
    bytes.extend(encode(
        &id,
        bytes.len() as u64,
        VAULT,
        &[
            &1u64.to_be_bytes(),
            blake3::hash(b"wrapped").as_bytes(),
            b"wrapped",
        ],
    ));
    bounds.push(bytes.len());
    for n in 1u64..=3 {
        bytes.extend(encode(
            &id,
            bytes.len() as u64,
            LOG,
            &[
                &n.to_be_bytes(),
                &[0],
                &[n as u8; 16],
                if n == 2 {
                    &[0x53; 600]
                } else {
                    b"opaque\0SSJ1"
                },
            ],
        ));
        bounds.push(bytes.len());
    }
    file.write_all_at(&bytes, 0).unwrap();
    (file, bytes, bounds)
}

#[test]
fn wrong_bytes_on_append_must_not_be_acknowledged() {
    let (file, bytes, _) = fixture();
    let before = scan(&file).unwrap();
    let mut j = Journal::open(file, before).unwrap();
    let result = j.append(LOG, &[&4u64.to_be_bytes(), &[0], &[4; 16], b"phone"], |f| {
        // Model storage returning successful writes but one changed byte.
        let payload = f.metadata()?.len() - TAG as u64 - 1;
        f.write_all_at(b"!", payload)?;
        sync(f)
    });
    let restart = scan(&j.file).unwrap();
    assert_eq!(restart.good, bytes.len() as u64);
    assert!(
        result.is_err(),
        "append acknowledged seq {}; restart has seq {} ({:?})",
        j.index.head(),
        restart.index.head(),
        restart.end
    );
}

#[test]
fn vault_append_mismatch_fences_without_rollback_or_publication() {
    let (file, bytes, _) = fixture();
    let before = scan(&file).unwrap();
    let mut j = Journal::open(file, before).unwrap();
    let payload = vec![0x89; 70000]; // mismatch beyond the first read-back chunk
    let result = j.append(
        VAULT,
        &[
            &2u64.to_be_bytes(),
            blake3::hash(&payload).as_bytes(),
            &payload,
        ],
        |f| {
            f.write_all_at(b"!", f.metadata()?.len() - 1 - TAG as u64)?;
            sync(f)
        },
    );
    assert!(
        matches!(result, Err(crate::error::Error::JournalRead { offset, kind: io::ErrorKind::InvalidData }) if offset == bytes.len() as u64)
    );
    let suspect = j.file.metadata().unwrap().len();
    assert!(suspect > bytes.len() as u64);
    assert_eq!(j.index.versions, 1);
    assert_eq!(j.read_vault().unwrap().1, b"wrapped");
    assert!(j.fence.admit().is_err());
    assert!(j.record([4; 16], "", b"next").is_err());
    assert!(j.barrier().is_err());
    assert_eq!(j.file.metadata().unwrap().len(), suspect);
    assert_eq!(j.index.head(), 3);
}

#[test]
fn every_byte_flip_and_every_interrupted_append() {
    let (f, bytes, bounds) = fixture();
    for i in 0..bytes.len() {
        f.write_all_at(&[bytes[i] ^ 1], i as u64).unwrap();
        let s = scan(&f).unwrap();
        let frame = bounds.partition_point(|&n| n <= i);
        let good = if frame == 0 { 0 } else { bounds[frame - 1] };
        assert_eq!(s.good, good as u64, "flip {i}");
        if frame + 1 == bounds.len() && i >= good + 8 {
            assert_eq!(s.end, End::Tail((bytes.len() - good) as u64))
        } else {
            assert!(matches!(s.end, End::Refuse(_)), "flip {i}: {:?}", s.end)
        }
        f.write_all_at(&bytes[i..=i], i as u64).unwrap();
    }
    for cut in (0..=bytes.len()).rev() {
        f.set_len(cut as u64).unwrap();
        let s = scan(&f).unwrap();
        let whole = bounds.partition_point(|&n| n <= cut);
        let good = if whole == 0 { 0 } else { bounds[whole - 1] };
        assert_eq!(s.good, good as u64);
        assert_eq!(s.index.head(), whole.saturating_sub(2) as u64);
        if whole == 0 {
            assert!(matches!(s.end, End::Refuse(_)))
        } else if cut == good {
            assert_eq!(s.end, End::Clean)
        } else {
            assert_eq!(s.end, End::Tail((cut - good) as u64))
        }
    }
}
#[test]
fn single_and_adjacent_faults_at_every_interior_byte_cannot_cut_records() {
    let (file, bytes, bounds) = fixture();
    // Include the last checksum byte AND the next mark together, even at
    // the boundary with the final record (no later pristine mark to find).
    for at in 0..bounds[3] {
        for width in 1..=2 {
            let fault: Vec<_> = bytes[at..at + width].iter().map(|b| b ^ 0xff).collect();
            file.write_all_at(&fault, at as u64).unwrap();
            assert!(
                matches!(scan(&file).unwrap().end, End::Refuse(_)),
                "byte {at}, width {width}"
            );
            file.write_all_at(&bytes[at..at + width], at as u64)
                .unwrap();
        }
    }
    // Cover the third record too. Give corruption *inside* its payload or
    // checksum a real successor: without one, final-frame damage alone is
    // intentionally indistinguishable from a torn append.
    let witness = encode(
        &[0x91; 16],
        bytes.len() as u64,
        VAULT,
        &[&2u64.to_be_bytes(), blake3::hash(b"v2").as_bytes(), b"v2"],
    );
    file.write_all_at(&witness, bytes.len() as u64).unwrap();
    let image = [bytes.as_slice(), witness.as_slice()].concat();
    for at in bounds[3]..bytes.len() {
        for width in 1..=2 {
            let fault: Vec<_> = image[at..at + width].iter().map(|b| b ^ 0xff).collect();
            file.write_all_at(&fault, at as u64).unwrap();
            assert!(
                matches!(scan(&file).unwrap().end, End::Refuse(_)),
                "byte {at}, width {width}"
            );
            file.write_all_at(&image[at..at + width], at as u64)
                .unwrap();
        }
    }
    // One acknowledged frame followed by part, not necessarily one byte,
    // of the next append. Neither mark nor EOF authenticates its length.
    let at = bounds[1];
    for cut in bounds[2] + 1..bounds[3] {
        file.set_len(cut as u64).unwrap();
        file.write_all_at(&bytes[bounds[2]..cut], bounds[2] as u64)
            .unwrap();
        file.write_all_at(&[0xed, 0xcb], (at + 6) as u64).unwrap();
        assert!(
            matches!(scan(&file).unwrap().end, End::Refuse(_)),
            "cut {cut}"
        );
    }
}

#[test]
fn every_mark_and_length_bit_of_last_record_preserves_checked_evidence() {
    let (file, bytes, bounds) = fixture();
    let off = bounds[bounds.len() - 2];
    for i in off..off + 8 {
        for bit in 0..8 {
            file.write_all_at(&[bytes[i] ^ (1 << bit)], i as u64)
                .unwrap();
            let scan = scan(&file).unwrap();
            assert_eq!(scan.good, off as u64);
            assert!(matches!(scan.end, End::Refuse(_)), "byte {i}, bit {bit}");
            let mut seen = Vec::new();
            scan.following(&file, |pos, kind, n| {
                seen.push((pos, kind.to_owned(), n));
                Ok(())
            })
            .unwrap();
            assert_eq!(seen, [(off as u64, "seq".to_owned(), 3)]);
        }
        file.write_all_at(&bytes[i..=i], i as u64).unwrap();
    }
}

#[test]
fn final_record_with_a_guard_is_evidence_even_after_junk() {
    let (f, b, _) = fixture();
    let off = b.len() as u64;
    let mut frame = encode(
        &[0x91; 16],
        off,
        LOG,
        &[&4u64.to_be_bytes(), &[0], &[4; 16], &[7; 700]],
    );
    for i in PREFIX..PREFIX + guard(layout(&frame).unwrap().1) {
        frame[i] ^= 1;
        for shift in 0..=1 {
            f.set_len(off).unwrap();
            f.write_all_at(&frame, off + shift).unwrap();
            let s = scan(&f).unwrap();
            assert_eq!(s.good, off);
            assert!(matches!(s.end, End::Refuse(_)));
            let mut seen = vec![];
            s.following(&f, |at, _, seq| {
                seen.push((at, seq));
                Ok(())
            })
            .unwrap();
            assert_eq!(seen, [(off + shift, 4)]);
        }
        frame[i] ^= 1;
    }
}

#[test]
fn inconclusive_checksum_search_never_authorizes_a_cut() {
    let (f, b, _) = fixture();
    let mut suffix = vec![0; 64 * 1024];
    for prefix in suffix[..32768].as_chunks_mut::<PREFIX>().0 {
        prefix[..4].copy_from_slice(MARK);
        prefix[4..8].copy_from_slice(&16384u32.to_be_bytes());
    }
    f.write_all_at(&suffix, b.len() as u64).unwrap();
    let s = scan(&f).unwrap();
    assert_eq!(s.end, End::Refuse(UNRESOLVED));
    assert!(!s.following(&f, |_, _, _| Ok(())).unwrap());
}

#[test]
fn displaced_foreign_body_is_self_locating_without_either_outer_word() {
    let (file, bytes, _) = fixture();
    for stored in [123, 1u64 << 42] {
        let mut frame = encode(
            &[7; 16],
            stored,
            LOG,
            &[&19u64.to_be_bytes(), &[0], &[1; 16], &[5; 310]],
        );
        frame[..8].fill(0xab);
        let from = bytes.len() as u64;
        file.set_len(from).unwrap();
        file.write_all_at(&frame, from + 17).unwrap();
        file.write_all_at(b"S", from + 17 + frame.len() as u64)
            .unwrap();
        let s = scan(&file).unwrap();
        assert!(matches!(s.end, End::Refuse(_)));
        let mut found = Vec::new();
        assert!(
            s.following(&file, |pos, label, n| {
                found.push((pos, label.to_owned(), n));
                Ok(())
            })
            .unwrap()
        );
        assert_eq!(
            found,
            [(
                from + 17,
                format!("foreign displaced stored_offset={stored} seq"),
                19
            )]
        );
    }
}

// Independent classic-format encoder: the length is not repeated in its body.
fn classic_record(id: &Id, offset: u64) -> Vec<u8> {
    let mut body = id.to_vec();
    body.extend(offset.to_be_bytes());
    body.extend(4u64.to_be_bytes());
    body.push(0);
    body.extend([4; 16]);
    body.extend(b"classic");
    let mut frame = b"SSJ1".to_vec();
    frame.extend((body.len() as u32).to_be_bytes());
    frame.push(LOG);
    frame.extend(&body);
    frame.extend(digest(id, offset, LOG, &body).as_bytes());
    frame
}

#[test]
fn partial_append_checks_embedded_classic_only_at_self_locating_boundaries() {
    let (file, bytes, _) = fixture();
    let off = bytes.len() as u64;
    let mut frame = encode(
        &[0x91; 16],
        off,
        LOG,
        &[&4u64.to_be_bytes(), &[0], &[4; 16], &[0x37; 8192]],
    );
    let mut nested = classic_record(&[0xda; 16], 900);
    nested[..8].fill(0xf8);
    frame[3850..3850 + nested.len()].copy_from_slice(&nested);
    let cut = 4096;
    file.write_all_at(&frame[..cut], off).unwrap();
    assert_eq!(scan(&file).unwrap().end, End::Tail(cut as u64));
    // Inside a payload, the length alone is not a locator for displaced
    // classic bytes. Restoring the mark as well must restore the refusal.
    frame[3854..3858].copy_from_slice(&((nested.len() - PREFIX - TAG) as u32).to_be_bytes());
    file.write_all_at(&frame[..cut], off).unwrap();
    assert_eq!(scan(&file).unwrap().end, End::Tail(cut as u64));
    frame[3850..3854].copy_from_slice(MARK);
    file.write_all_at(&frame[..cut], off).unwrap();
    assert_eq!(
        scan(&file).unwrap().end,
        End::Refuse("valid frame after damage")
    );
    frame[3850 + nested.len() - 1] ^= 1;
    file.write_all_at(&frame[..cut], off).unwrap();
    assert_eq!(scan(&file).unwrap().end, End::Tail(cut as u64));
}

#[test]
fn unmarked_classic_with_correct_declared_length_is_still_located_in_place() {
    let (file, bytes, _) = fixture();
    let from = bytes.len() as u64;
    let mut record = classic_record(&[0xda; 16], from + 1);
    record[..4].fill(b'?');
    file.write_all_at(b"!", from).unwrap();
    file.write_all_at(&record, from + 1).unwrap();
    let s = scan(&file).unwrap();
    assert_eq!(s.end, End::Refuse("valid frame after damage"));
    let mut found = vec![];
    assert!(
        s.following(&file, |off, _, seq| {
            found.push((off, seq));
            Ok(())
        })
        .unwrap()
    );
    assert_eq!(found, [(from + 1, 4)]);
}

#[test]
fn only_the_first_recovery_window_starts_at_the_uncertified_boundary() {
    let (file, bytes, _) = fixture();
    let from = bytes.len() as u64;
    let mut displaced = classic_record(&[0xda; 16], 900);
    displaced[..4].fill(b'?');
    file.write_all_at(&displaced, from).unwrap();
    file.write_all_at(&displaced, from + MAX_FRAME as u64)
        .unwrap();
    let s = scan(&file).unwrap();
    assert_eq!(s.end, End::Refuse("valid frame after damaged mark"));
    let mut found = vec![];
    assert!(
        s.following(&file, |off, _, seq| {
            found.push((off, seq));
            Ok(())
        })
        .unwrap()
    );
    assert_eq!(found, [(from, 4)]);
}

#[test]
fn max_record_short_write_is_not_budget_damage() {
    let (file, bytes, _) = fixture();
    let off = bytes.len() as u64;
    let frame = encode(
        &[0x91; 16],
        off,
        LOG,
        &[&4u64.to_be_bytes(), &[0], &[4; 16], &vec![0x35; MAX_RECORD]],
    );
    file.write_all_at(&frame[..4096], off).unwrap();
    assert_eq!(scan(&file).unwrap().end, End::Tail(4096));
}

#[test]
fn classic_record_in_a_mixed_history_requires_a_locator_or_declared_length() {
    let (f, b, _) = fixture();
    let off = b.len() as u64;
    let mut record = classic_record(&[0x91; 16], off);
    f.write_all_at(&record, off).unwrap();
    assert_eq!(scan(&f).unwrap().index.head(), 4);
    record[..8].fill(0xab);
    f.write_all_at(b"?", off).unwrap();
    f.write_all_at(&record, off + 1).unwrap();
    f.write_all_at(b"S", off + 1 + record.len() as u64).unwrap();
    assert_eq!(scan(&f).unwrap().end, End::Tail(record.len() as u64 + 2));
    // Same faulty length and mark, but in place: the classic locator is
    // sufficient and must be checked regardless of the prefix format.
    f.write_all_at(&record, off).unwrap();
    assert_eq!(
        scan(&f).unwrap().end,
        End::Refuse("valid frame after damage")
    );
}

#[test]
fn authenticated_but_wrong_is_not_a_torn_write() {
    let (f, b, bounds) = fixture();
    let off = b.len() as u64;
    let id = [0x91; 16];
    for frame in [
        encode(
            &[3; 16],
            off,
            LOG,
            &[&4u64.to_be_bytes(), &[0], &[4; 16], b"foreign"],
        ),
        b[bounds[3]..].to_owned(),
        encode(
            &id,
            off,
            LOG,
            &[&5u64.to_be_bytes(), &[0], &[4; 16], b"gap"],
        ),
        encode(
            &id,
            off,
            LOG,
            &[&3u64.to_be_bytes(), &[0], &[4; 16], b"repeat"],
        ),
        encode(
            &id,
            off,
            LOG,
            &[&4u64.to_be_bytes(), &[0], &[1; 16], b"duplicate id"],
        ),
        encode(
            &id,
            off,
            VAULT,
            &[&2u64.to_be_bytes(), &[0; 32], b"bad ETag"],
        ),
        encode(
            &id,
            off,
            VAULT,
            &[&3u64.to_be_bytes(), blake3::hash(b"v").as_bytes(), b"v"],
        ),
    ] {
        f.set_len(off).unwrap();
        f.write_all_at(&frame, off).unwrap();
        let s = scan(&f).unwrap();
        assert_eq!(s.good, off);
        assert!(matches!(s.end, End::Refuse(_)));
    }
    let header = bounds[0] as u64;
    f.set_len(header).unwrap();
    f.write_all_at(
        &encode(
            &id,
            header,
            LOG,
            &[&1u64.to_be_bytes(), &[0], &[9; 16], b"before vault"],
        ),
        header,
    )
    .unwrap();
    assert!(matches!(
        scan(&f).unwrap().end,
        End::Refuse("log without a current vault header")
    ));
    f.set_len(0).unwrap();
    f.write_all_at(&encode(&id, 0, HEADER, &[&2u32.to_be_bytes()]), 0)
        .unwrap();
    assert!(matches!(scan(&f).unwrap().end, End::Refuse(_)));
}
#[test]
fn tail_search_crosses_windows_and_ignores_sequence_expectations() {
    let (f, b, _) = fixture();
    let from = b.len() as u64;
    let window = MAX_FRAME as u64;
    for extra in [
        1,
        65535,
        window - 3,
        window - 2,
        window - 1,
        window,
        window + 1,
    ] {
        let off = from + extra;
        f.set_len(from).unwrap();
        f.write_all_at(
            &encode(
                &[0x91; 16],
                off,
                LOG,
                &[&99u64.to_be_bytes(), &[0], &[99; 16], b"later"],
            ),
            off,
        )
        .unwrap();
        let s = scan(&f).unwrap();
        assert_eq!(s.good, from);
        assert!(matches!(s.end, End::Refuse(_)));
        let mut seen = Vec::new();
        s.following(&f, |a, b, c| {
            seen.push((a, b.to_owned(), c));
            Ok(())
        })
        .unwrap();
        assert_eq!(seen, [(off, "seq".to_owned(), 99)]);
    }
    f.set_len(from).unwrap();
    f.set_len(from + MAX_FRAME as u64 + 1).unwrap();
    assert_eq!(
        scan(&f).unwrap().end,
        End::Refuse("invalid suffix larger than one frame")
    );
}
#[test]
fn checksum_evidence_does_not_require_a_usable_locator_type_or_sequence() {
    let (file, bytes, _) = fixture();
    let from = bytes.len() as u64;
    let frames = [
        encode(&[8; 16], 0, HEADER, &[&1u32.to_be_bytes()]),
        encode(&[0x91; 16], 9, LOG, &[&42u64.to_be_bytes()]),
        encode(&[0x91; 16], from + 1, 99, &[]),
    ];
    for frame in frames {
        file.set_len(from).unwrap();
        file.write_all_at(b"?", from).unwrap();
        file.write_all_at(&frame, from + 1).unwrap();
        let s = scan(&file).unwrap();
        assert!(matches!(s.end, End::Refuse(_)));
        assert_eq!(s.good, from);
        let mut reports = Vec::new();
        s.following(&file, |off, label, n| {
            reports.push(format!("{off} {label}={n}"));
            Ok(())
        })
        .unwrap();
        assert_eq!(reports.len(), 1);
        let label = match frame[8] {
            HEADER => "foreign displaced stored_offset=0 header=0",
            LOG => "displaced stored_offset=9 seq=42",
            _ => "type=99",
        };
        assert!(reports[0].ends_with(label));
    }
}

#[test]
fn failing_sync_never_publishes_and_next_write_removes_failed_frame_first() {
    let (f, _, _) = fixture();
    let s = scan(&f).unwrap();
    let good = s.good;
    let mut j = Journal::open(f, s).unwrap();
    let fields: &[&[u8]] = &[&4u64.to_be_bytes(), &[0], &[4; 16], b"failed long write"];
    assert!(
        j.append(LOG, fields, |_| Err(io::ErrorKind::StorageFull.into()))
            .is_err()
    );
    assert!(j.dirty);
    assert_eq!(j.good, good);
    assert_eq!(j.index.head(), 3);
    assert!(j.index.sequence(&[4; 16]).is_none());
    assert!(j.file.metadata().unwrap().len() > good);
    j.record([5; 16], "", b"x").unwrap();
    let s = scan(&j.file).unwrap();
    assert_eq!(s.end, End::Clean);
    assert_eq!(s.index.head(), 4);
    assert_eq!(s.index.sequence(&[5; 16]), Some(4));
    assert!(s.index.sequence(&[4; 16]).is_none());
}

#[test]
fn live_read_checks_identity_and_record_fields_even_with_a_valid_checksum() {
    let (f, _, _) = fixture();
    let scan = scan(&f).unwrap();
    let off = scan.good;
    let mut j = Journal::open(f, scan).unwrap();
    j.record([4; 16], "d", b"bytes").unwrap();
    let mut buf = Vec::new();
    assert_eq!(
        j.read_record(4, &mut buf).unwrap(),
        ([4; 16], &b"bytes"[..])
    );
    for (id, position, typ, seq, device, rid) in [
        (j.id, off, LOG, 4u64, b'!', [4; 16]),
        (j.id, off, LOG, 4, b'd', [3; 16]),
        (j.id, off, LOG, 3, b'd', [4; 16]),
        (j.id, off, VAULT, 4, b'd', [4; 16]),
        (j.id, off + 1, LOG, 4, b'd', [4; 16]),
        ([1; 16], off, LOG, 4, b'd', [4; 16]),
    ] {
        let frame = encode(
            &id,
            position,
            typ,
            &[&seq.to_be_bytes(), &[1, device], &rid, b"bytes"],
        );
        j.file.write_all_at(&frame, off).unwrap();
        assert!(
            matches!(j.read_record(4, &mut buf), Err(crate::error::Error::JournalRead {offset, ..}) if offset == off)
        );
    }
}

#[test]
fn a_fenced_journal_does_not_truncate_for_a_blob_barrier() {
    let (f, _, _) = fixture();
    let scan = scan(&f).unwrap();
    let mut j = Journal::open(f, scan).unwrap();
    let fields: &[&[u8]] = &[&4u64.to_be_bytes(), &[0], &[4; 16], b"not synced"];
    assert!(
        j.append(LOG, fields, |_| Err(io::ErrorKind::StorageFull.into()))
            .is_err()
    );
    let len = j.file.metadata().unwrap().len();
    j.file
        .write_all_at(b"!", j.index.records[0].offset)
        .unwrap();
    assert!(j.read_record(1, &mut Vec::new()).is_err());
    assert!(j.barrier().is_err());
    assert_eq!(j.file.metadata().unwrap().len(), len);
    assert!(j.record([5; 16], "", b"later").is_err());
}

#[test]
fn refused_or_uncut_input_must_not_give_a_writer() {
    for bad_header in [false, true] {
        let (f, b, _) = fixture();
        let off = if bad_header { 0 } else { b.len() as u64 };
        f.write_all_at(b"broken", off).unwrap();
        let s = scan(&f).unwrap();
        assert!(Journal::open(f, s).is_err());
    }
}
