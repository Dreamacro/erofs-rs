use super::*;
use crate::{
    backend::SliceImage,
    tests::{Source, ready},
    types::MAGIC_NUMBER,
};
use bytes::BufMut;
use core::sync::atomic::{AtomicBool, AtomicUsize};
#[cfg(codecs)]
use {crate::tests::Read, core::sync::atomic::Ordering::Relaxed};

// Independent native liblz4, liblzma (MicroLZMA), zlib (raw), and libzstd
// samples: 700 'A' bytes followed by 325 'B' bytes. No encoder is needed at runtime.
fn samples() -> Vec<(u8, Encoding, &'static [u8])> {
    vec![
        (
            0,
            Encoding::Lz4,
            &[
                31, 65, 1, 0, 255, 255, 170, 31, 66, 1, 0, 255, 45, 80, 66, 66, 66, 66, 66,
            ],
        ),
        (
            1,
            Encoding::Lzma(32768),
            &[
                162, 32, 239, 251, 191, 254, 139, 14, 32, 28, 116, 69, 67, 204, 0,
            ],
        ),
        (
            2,
            Encoding::Deflate,
            &[115, 116, 28, 5, 163, 96, 104, 2, 167, 81, 64, 57, 0, 0],
        ),
        (
            3,
            Encoding::Zstd(1 << 20),
            &[
                40, 181, 47, 253, 100, 1, 3, 109, 0, 0, 24, 65, 65, 66, 2, 0, 65, 64, 21, 183, 42,
                128, 5, 33, 217, 163, 44,
            ],
        ),
    ]
}

fn enabled_samples() -> impl Iterator<Item = (u8, Encoding, &'static [u8])> {
    samples()
        .into_iter()
        .filter(|(_, encoding, _)| encoding.require_enabled().is_ok())
}

fn expected() -> Vec<u8> {
    [vec![b'A'; 700], vec![b'B'; 325]].concat()
}

fn padded(payload: &[u8]) -> Vec<u8> {
    let mut block = vec![0; 512];
    block[512 - payload.len()..].copy_from_slice(payload);
    block
}

// A compact inode with Full compression indexes: [0, 1025) is compressed,
// [1025, 1500) is shifted PLAIN. The last logical block crosses both extents.
fn image(algorithm: u8, payload: &[u8]) -> Vec<u8> {
    let mut data = vec![0; 5120];
    (&mut data[1024..]).put_u32_le(MAGIC_NUMBER);
    data[1036] = 9;
    (&mut data[1064..]).put_u32_le(4);
    data[1104] = 3; // Compression configuration and leading zero padding.
    (&mut data[1108..]).put_u16_le(1 << algorithm);
    data[1152] = if algorithm < 2 { 14 } else { 6 };
    match algorithm {
        1 => (&mut data[1154..]).put_u32_le(32768),
        2 => data[1154] = 15,
        3 => data[1155] = 10,
        _ => {}
    }
    data[2080] = 2; // CompressedFull, compact inode, nid 1.
    (&mut data[2084..]).put_u16_le(0o100644);
    (&mut data[2088..]).put_u32_le(1500);
    data[2118] = algorithm;
    for (at, kind, within, block) in [(2128, 1u16, 0u16, 8u32), (2136, 2, 0, 1), (2144, 0, 1, 9)] {
        let mut fields = &mut data[at..];
        fields.put_u16_le(kind);
        fields.put_u16_le(within);
        fields.put_u32_le(block);
    }
    data[4096..4608].copy_from_slice(&padded(payload));
    data[4608..5083].fill(b'C');
    data
}

fn metadata(data: &[u8]) -> (EroFSCore, Inode) {
    let core = EroFSCore::new(&data[1024..1152]).unwrap();
    let inode = core.parse_inode(&data[2080..2144], 1).unwrap();
    (core, inode)
}

fn plan(data: &[u8], offset: u64) -> Result<BlockPlan> {
    let (core, inode) = metadata(data);
    let mut plan = core.plan_inode_read(&inode, offset)?;
    while let BlockPlan::CompressionMetadata {
        source: ReadSource::Device(0),
        offset,
        size,
        reader,
    } = plan
    {
        let bytes = data
            .get(offset as usize..offset as usize + size)
            .ok_or_else(|| Error::OutOfBounds("test metadata truncated".into()))?;
        plan = reader.resume(&core, offset, bytes)?;
    }
    Ok(plan)
}

#[test]
fn plain_holes_and_fragments_do_not_require_codecs() {
    let wanted: Vec<u8> = (0..512).map(|n| n as u8).collect();
    for compact in [false, true] {
        let mut data = image(0, &[]);
        data[2080] = if compact { 6 } else { 2 };
        (&mut data[2088..]).put_u32_le(512);
        data[2120..2152].fill(0);
        data[if compact { 2124 } else { 2132 }] = if compact { 7 } else { 8 };
        data[4096..4608].copy_from_slice(&wanted);
        check_image(&data, &wanted);
        data[2116] = 0x10; // Interlaced PLAIN uses the same feature-independent mapping.
        check_image(&data, &wanted);
    }
    for bits in 0..4 {
        let mut data = image(0, &[]);
        let record_size = 4usize << bits;
        (&mut data[2088..]).put_u32_le(512);
        data[2112..2240].fill(0);
        data[2112] = 1;
        data[2116] = 1 | (bits << 1);
        let mut at = 2120usize.next_multiple_of(record_size);
        if bits == 0 {
            (&mut data[at..]).put_u64_le(4096);
            at += 8;
        } else {
            (&mut data[at + 4..]).put_u32_le(4096);
        }
        check_image(&data, &[0; 512]);
        (&mut data[at..]).put_u32_le(512);
        data[4096..4608].copy_from_slice(&wanted);
        check_image(&data, &wanted);
    }
    let mut data = image(0, &[]);
    data[1104] |= 0x20;
    (&mut data[1120..]).put_u64_le(16);
    (&mut data[2088..]).put_u32_le(17);
    (&mut data[2112..]).put_u64_le((1 << 63) | 7);
    (&mut data[2564..]).put_u16_le(0o100644);
    (&mut data[2568..]).put_u32_le(512);
    data[2576] = 8; // Flat packed inode.
    data[4096..4608].copy_from_slice(&wanted);
    check_image(&data, &wanted[7..24]);
    for size in [6u32, 23] {
        (&mut data[2568..]).put_u32_le(size);
        let source = Source {
            data: SliceImage::new(&data),
            reads: AtomicUsize::new(0),
            fail: AtomicBool::new(false),
        };
        let fs = crate::EroFS::new(&source).unwrap();
        let afs = ready(crate::r#async::EroFS::new(&source)).unwrap();
        let inode = fs.get_inode(1).unwrap();
        assert!(matches!(
            fs.get_inode_data(&inode, 0),
            Err(Error::CorruptedData(_))
        ));
        assert!(matches!(
            ready(afs.read_inode_data(&inode, 0)),
            Err(Error::CorruptedData(_))
        ));
    }
}

#[test]
fn external_compressed_data_and_primary_inline_tails() {
    for (algorithm, encoding, payload) in samples() {
        for inline in [false, true] {
            let mut data = image(algorithm, payload);
            let blob = data[4096..5120].to_vec();
            data[1060] = 10;
            data[1104] |= 8;
            data[1110] = 1;
            data[1112] = 10;
            data[1344] = 2;
            data[1348] = if inline { 4 } else { 8 };
            let wanted = if inline {
                data[1104] |= 0x10;
                (&mut data[2088..]).put_u32_le(1025);
                (&mut data[2114..]).put_u16_le(payload.len() as u16);
                data[2116] = 8;
                data[2144..2152].copy_from_slice(&[2, 0, 0, 0, 2, 0, 0, 0]);
                data[2152..2152 + payload.len()].copy_from_slice(payload);
                expected()
            } else {
                data[4096..5120].fill(0xcc); // Must read the blob, not the primary payload.
                [expected(), vec![b'C'; 475]].concat()
            };
            let sources = [&data, &blob].map(|data| Source {
                data: SliceImage::new(data),
                reads: AtomicUsize::new(0),
                fail: AtomicBool::new(false),
            });
            let fs = crate::EroFS::new_with_devices(&sources[0], vec![&sources[1]]).unwrap();
            let afs = ready(crate::r#async::EroFS::new_with_devices(
                &sources[0],
                vec![&sources[1]],
            ))
            .unwrap();
            let inode = fs.get_inode(1).unwrap();
            if !inline {
                assert_eq!(&*fs.get_inode_data(&inode, 1025).unwrap(), &[b'C'; 475]);
                assert_eq!(
                    ready(afs.read_inode_data(&inode, 1025)).unwrap(),
                    [b'C'; 475]
                );
            }
            if encoding.require_enabled().is_err() {
                assert!(matches!(
                    fs.get_inode_data(&inode, 0),
                    Err(Error::NotSupported(_))
                ));
                assert!(matches!(
                    ready(afs.read_inode_data(&inode, 0)),
                    Err(Error::NotSupported(_))
                ));
                continue;
            }
            for offset in [0, 699, 1024] {
                let bytes = fs.get_inode_data(&inode, offset).unwrap();
                assert!(!bytes.is_empty());
                assert_eq!(
                    &*bytes,
                    &wanted[offset as usize..offset as usize + bytes.len()]
                );
                assert_eq!(ready(afs.read_inode_data(&inode, offset)).unwrap(), &*bytes);
            }
        }
    }
    // A whole-file fragment can also refer to a flat packed inode on a device.
    let mut data = image(0, &[]);
    data[1060] = 10;
    data[1104] |= 0x28;
    data[1110] = 1;
    data[1112] = 10;
    data[1344] = 1;
    data[1348] = 8;
    (&mut data[1120..]).put_u64_le(16);
    (&mut data[2088..]).put_u32_le(17);
    (&mut data[2112..]).put_u64_le((1 << 63) | 7);
    (&mut data[2564..]).put_u16_le(0o100644);
    (&mut data[2568..]).put_u32_le(512);
    data[2576] = 8;
    let blob: Vec<u8> = (0..512).map(|n| n as u8).collect();
    let sources = [&data, &blob].map(|data| Source {
        data: SliceImage::new(data),
        reads: AtomicUsize::new(0),
        fail: AtomicBool::new(false),
    });
    let fs = crate::EroFS::new_with_devices(&sources[0], vec![&sources[1]]).unwrap();
    let afs = ready(crate::r#async::EroFS::new_with_devices(
        &sources[0],
        vec![&sources[1]],
    ))
    .unwrap();
    let inode = fs.get_inode(1).unwrap();
    assert_eq!(&*fs.get_inode_data(&inode, 0).unwrap(), &blob[7..24]);
    assert_eq!(ready(afs.read_inode_data(&inode, 0)).unwrap(), &blob[7..24]);
}

#[test]
fn compact_pack_boundaries_and_entry_decoding() {
    let (core, mut inode) = metadata(&image(0, &[]));
    inode.data = InodeData::CompressedCompact;
    inode.data_size = 24 * 512;
    let mut layout = Index::new(&core, &inode, 0, &[0, 0, 0, 0, 1, 0, 0, 0]).unwrap();
    for (index, expected) in [
        (0, (8, 0, 8)),
        (5, (24, 1, 8)),
        (6, (32, 0, 32)),
        (21, (32, 15, 32)),
        (22, (64, 0, 8)),
        (23, (64, 1, 8)),
    ] {
        assert_eq!(layout.pack(index).unwrap(), expected);
    }
    assert!(matches!(layout.pack(24), Err(Error::CorruptedData(_))));
    // 16 packed 14-bit entries: HEAD, NONHEAD distances 1..13, HEAD(+17),
    // final NONHEAD with forward distance 73; preceding physical block = 10.
    let pack = [
        0, 80, 0, 40, 0, 14, 128, 4, 96, 1, 104, 0, 30, 128, 8, 96, 2, 168, 0, 46, 128, 12, 96, 3,
        24, 1, 37, 129, 10, 0, 0, 0,
    ];
    let Some(Entry::Head(head)) = layout.entry(20, 32, &pack).unwrap() else {
        panic!("HEAD expected")
    };
    assert_eq!((head.start, head.block), (20 * 512 + 17, 12));
    assert!(matches!(
        layout.entry(21, 32, &pack).unwrap(),
        Some(Entry::NonHead(NonHead {
            back: 1,
            blocks: None
        }))
    ));
    assert!(layout.entry(20, 32, &pack[..31]).unwrap().is_none());

    // With block-count indexes the base is the first physical block, not its
    // predecessor. Change the first NONHEAD from distance 1 to CBLKCNT | 1.
    let mut pack = pack;
    pack[3] |= 2;
    layout.big1 = true;
    layout.big2 = true;
    let Some(Entry::Head(head)) = layout.entry(20, 32, &pack).unwrap() else {
        panic!("HEAD expected")
    };
    assert_eq!((head.start, head.block), (20 * 512 + 17, 11));
}

#[test]
fn compact_last_nonhead_and_wrapping_predictor() {
    let (core, mut inode) = metadata(&image(0, &[]));
    inode.data = InodeData::CompressedCompact;
    let layout = Index::new(&core, &inode, 0, &[0; 8]).unwrap();
    let pack = [0, 0x10, 7, 0x20, 255, 255, 255, 255];
    assert!(matches!(
        layout.entry(0, 8, &pack).unwrap(),
        Some(Entry::Head(Head { block: 0, .. }))
    ));
    assert!(matches!(
        layout.entry(1, 8, &pack).unwrap(),
        Some(Entry::NonHead(NonHead {
            back: 1,
            blocks: None
        }))
    ));
    // Reconstructed 2048 is a distance, NOT an encoded CBLKCNT marker.
    let pack = [255, 0x27, 7, 0x20, 0, 0, 0, 0];
    assert!(matches!(
        layout.entry(1, 8, &pack).unwrap(),
        Some(Entry::NonHead(NonHead {
            back: 2048,
            blocks: None
        }))
    ));
}

#[test]
fn block_count_markers_are_not_lookback_distances() {
    let (core, mut inode) = metadata(&image(0, &[]));
    inode.data = InodeData::CompressedCompact;
    let mut layout = Index::new(&core, &inode, 0, &[0; 8]).unwrap();
    assert!(matches!(
        layout.nonhead(CBLKCNT | 1),
        Err(Error::CorruptedData(_))
    ));
    layout.big1 = true;
    layout.big2 = true;
    assert!(matches!(
        layout.nonhead(CBLKCNT | 1),
        Ok(NonHead {
            back: 1,
            blocks: Some(1)
        })
    ));
    for bad in [0, 1, CBLKCNT] {
        assert!(matches!(layout.nonhead(bad), Err(Error::CorruptedData(_))));
    }
    assert!(matches!(
        layout.nonhead(CBLKCNT | 2),
        Ok(NonHead {
            back: 1,
            blocks: Some(2)
        })
    ));
    assert!(matches!(
        layout.nonhead(2),
        Ok(NonHead {
            back: 2,
            blocks: None
        })
    ));
}

fn feed(plan: BlockPlan, core: &EroFSCore, at: u64, data: &[u8]) -> Result<BlockPlan> {
    let BlockPlan::CompressionMetadata {
        source: ReadSource::Device(0),
        offset,
        size,
        reader,
    } = plan
    else {
        panic!("metadata request expected")
    };
    assert_eq!((offset, size), (at, data.len()));
    reader.resume(core, at, data)
}

#[test]
fn configuration_records_follow_ext_slots_and_four_byte_alignment() {
    let (mut core, inode) = metadata(&image(0, &[]));
    core.super_block.ext_slots = 3;
    core.super_block.compr_algs = 15;
    let mut plan = core.plan_inode_read(&inode, 0).unwrap();
    let mut lzma = [0; 14];
    (&mut lzma[..]).put_u32_le(32768);
    // An extended 15-byte LZ4 config forces alignment padding before LZMA.
    for (at, config) in [
        (1200, &[0; 15][..]),
        (1220, &lzma[..]),
        (1236, &[15, 0, 0, 0, 0, 0][..]),
        (1244, &[0, 10, 0, 0, 0, 0][..]),
    ] {
        plan = feed(plan, &core, at, &(config.len() as u16).to_le_bytes()).unwrap();
        plan = feed(plan, &core, at + 2, config).unwrap();
    }
    let BlockPlan::CompressionMetadata {
        source: ReadSource::Device(0),
        offset,
        size,
        reader,
    } = plan
    else {
        panic!("header expected")
    };
    assert_eq!((offset, size), (2112, 8));
    assert_eq!(
        (reader.lzma_dict_size, reader.zstd_window_size),
        (32768, 1 << 20)
    );
}

#[test]
fn invalid_configuration_and_unsupported_formats_are_rejected() {
    for algorithm in 0..4 {
        for size in [0, 1, 5] {
            let mut data = image(algorithm, &[]);
            data[1152] = size;
            assert!(matches!(plan(&data, 0), Err(Error::CorruptedData(_))));
        }
    }
    for dictionary in [0u32, 4095, MAX_LZMA_DICT_SIZE + 1] {
        let mut data = image(1, &[]);
        (&mut data[1154..]).put_u32_le(dictionary);
        assert!(matches!(plan(&data, 0), Err(Error::CorruptedData(_))));
    }
    for (algorithm, at, value) in [(1, 1158, 1), (3, 1154, 1)] {
        let mut data = image(algorithm, &[]);
        data[at] = value;
        assert!(matches!(plan(&data, 0), Err(Error::NotSupported(_))));
    }
    for (algorithm, at, value) in [(2, 1154, 16), (3, 1155, 11)] {
        let mut data = image(algorithm, &[]);
        data[at] = value;
        assert!(matches!(plan(&data, 0), Err(Error::CorruptedData(_))));
    }
}

#[test]
fn deflate_accepts_zero_window_bits() {
    let (_, encoding, payload) = samples().into_iter().find(|(alg, _, _)| *alg == 2).unwrap();
    let mut data = image(2, payload);
    data[1154] = 0;
    let BlockPlan::Encoded(extent) = plan(&data, 0).unwrap() else {
        panic!("encoded extent expected");
    };
    let decoded = extent.decode(&padded(payload), usize::MAX);
    if encoding.require_enabled().is_ok() {
        assert_eq!(decoded.unwrap(), expected());
    } else {
        assert!(matches!(decoded, Err(Error::NotSupported(_))));
    }
}

#[test]
fn head2_bitmap_and_codec_feature_selection() {
    for (algorithm, encoding, payload) in samples() {
        let mut data = image(algorithm, payload);
        let BlockPlan::Encoded(extent) = plan(&data, 0).unwrap() else {
            panic!("encoded extent expected")
        };
        let decoded = extent.decode(&padded(payload), usize::MAX);
        if encoding.require_enabled().is_ok() {
            assert_eq!(decoded.unwrap(), expected());
        } else {
            assert!(matches!(decoded, Err(Error::NotSupported(_))));
        }
        data[2118] <<= 4;
        data[2128] = 3;
        assert!(matches!(plan(&data, 0), Err(Error::CorruptedData(_))));
        data[1104] |= 8;
        assert!(matches!(plan(&data, 0), Ok(BlockPlan::Encoded(_))));
        data[1108] = 0;
        assert!(matches!(plan(&data, 0), Err(Error::CorruptedData(_))));
    }
}

#[test]
fn full_index_walk_checks_lookback_and_block_counts() {
    let algorithm = samples()[0].0;
    for (at, bytes) in [
        (2128, &[2, 0][..]),
        (2140, &[0, 0][..]),
        (2140, &[2, 0][..]),
    ] {
        let mut data = image(algorithm, &[]);
        data[at..at + bytes.len()].copy_from_slice(bytes);
        assert!(matches!(plan(&data, 0), Err(Error::CorruptedData(_))));
    }
    let mut data = image(algorithm, &[]);
    data[2116] = 2;
    assert!(matches!(plan(&data, 0), Err(Error::CorruptedData(_))));
    (&mut data[2140..]).put_u16_le(CBLKCNT | 1);
    assert!(matches!(plan(&data, 0), Ok(BlockPlan::Encoded(_))));
    (&mut data[2140..]).put_u16_le(CBLKCNT | 2);
    assert!(matches!(
        plan(&data, 0),
        Ok(BlockPlan::Encoded(EncodedExtent { size: 1024, .. }))
    ));
}

#[test]
fn decoded_extent_limit_is_checked_before_decoding() {
    let algorithm = samples()[0].0;
    for length in [MAX_DECODED_SIZE, MAX_DECODED_SIZE + 1] {
        let count = length.div_ceil(512) as usize;
        let mut data = image(algorithm, &[]);
        data.resize(2128 + count * 8, 0);
        (&mut data[2088..]).put_u32_le(length as u32);
        for index in 1..count {
            let at = 2128 + index * 8;
            data[at..at + 8].fill(0);
            data[at] = 2;
            (&mut data[at + 4..]).put_u16_le(index.min(2047) as u16);
        }
        // Full-index fixtures also cover long lookbacks across metadata pages.
        // These reader-only formats do not need hidden production builder knobs.
        for offset in [0, length / 2 + 17, length - 1] {
            let result = plan(&data, offset);
            if length == MAX_DECODED_SIZE {
                assert!(
                    matches!(result, Ok(BlockPlan::Encoded(EncodedExtent { decoded_size, .. })) if decoded_size as u64 == length)
                );
            } else {
                assert!(matches!(result, Err(Error::NotSupported(_))));
            }
        }
    }
}

#[cfg(codecs)]
#[test]
fn codec_samples_require_complete_input_and_exact_output() {
    let wanted = expected();
    for (algorithm, encoding, payload) in enabled_samples() {
        let mut extent = EncodedExtent {
            source: ReadSource::Device(0),
            offset: 0,
            size: 512,
            decoded_size: 1025,
            skip: 0,
            encoding,
            partial: false,
            zero_padding: true,
        };
        let input = padded(payload);
        assert_eq!(
            extent.decode(&input, usize::MAX).unwrap(),
            wanted,
            "algorithm {algorithm}"
        );
        extent.skip = 701;
        assert_eq!(extent.decode(&input, usize::MAX).unwrap(), wanted[701..]);
        assert_eq!(extent.decode(&input, 13).unwrap(), wanted[701..714]);
        extent.skip = 0;
        for size in [1024, 1026] {
            extent.decoded_size = size;
            assert!(matches!(
                extent.decode(&input, usize::MAX),
                Err(Error::CorruptedData(_))
            ));
        }
        extent.decoded_size = 1025;
        for bad in [
            vec![0; 512],
            padded(&payload[..payload.len() - 1]),
            padded(&[payload, &[0]].concat()),
            input[..511].to_vec(),
        ] {
            assert!(
                matches!(extent.decode(&bad, 13), Err(Error::CorruptedData(_))),
                "algorithm {algorithm}"
            );
        }
    }
}

#[cfg(feature = "lzma")]
#[test]
fn microlzma_properties_are_validated_before_decoder_construction() {
    for properties in [8, 44, 224, 225, 254] {
        let input = [!properties, 0, 0, 0, 0];
        let error = decode_microlzma(&input, &mut [0; 1], 32768, false).unwrap_err();
        assert!(
            matches!(error, Error::CorruptedData(ref message) if message == "invalid MicroLZMA properties")
        );
    }
}

#[cfg(feature = "lzma")]
#[test]
fn microlzma_prefixes_wrap_history_without_accepting_incomplete_streams() {
    // Native liblzma MicroLZMA: 65536 'A' bytes and 513 'B' bytes, 4 KiB dictionary.
    let payload = [
        162, 32, 239, 251, 191, 254, 163, 177, 94, 229, 248, 63, 178, 170, 38, 85, 248, 104, 112,
        65, 112, 21, 15, 141, 253, 30, 76, 27, 138, 66, 183, 25, 244, 105, 24, 113, 174, 102, 35,
        138, 138, 77, 47, 163, 13, 217, 127, 166, 227, 140, 35, 17, 83, 224, 89, 24, 197, 117, 138,
        226, 119, 248, 182, 148, 127, 12, 106, 192, 222, 116, 73, 100, 92, 159, 171, 146, 5, 73,
        161, 0, 0,
    ];
    let wanted = [vec![b'A'; 65536], vec![b'B'; 513]].concat();
    for dictionary in [4096, MAX_LZMA_DICT_SIZE] {
        for size in [
            1,
            273,
            4095,
            4096,
            4097,
            32768,
            65535,
            65536,
            65537,
            wanted.len(),
        ] {
            let mut output = vec![0; size];
            decode_microlzma(&payload, &mut output, dictionary, true).unwrap();
            assert_eq!(output, wanted[..size]);
        }
        let mut output = vec![0; wanted.len()];
        decode_microlzma(&payload, &mut output, dictionary, false).unwrap();
        assert_eq!(output, wanted);
        for size in [wanted.len() - 1, wanted.len() + 1] {
            assert!(decode_microlzma(&payload, &mut vec![0; size], dictionary, false).is_err());
        }
        for cut in 0..payload.len() {
            assert!(decode_microlzma(&payload[..cut], &mut output, dictionary, false).is_err());
        }
        // An unreferenced suffix need not be complete or valid.
        let mut prefix = [0; 4097];
        decode_microlzma(&payload[..payload.len() - 5], &mut prefix, dictionary, true).unwrap();
        assert_eq!(prefix, [b'A'; 4097]);
        for extra in [1, 4096, 65536] {
            let mut trailing = payload.to_vec();
            trailing.resize(trailing.len() + extra, 0);
            assert!(decode_microlzma(&trailing, &mut output, dictionary, false).is_err());
            decode_microlzma(&trailing, &mut prefix, dictionary, true).unwrap();
            assert_eq!(prefix, [b'A'; 4097]);
        }
    }
}

#[cfg(feature = "zstd")]
#[test]
fn zstd_checks_checksum_window_descriptor_and_content_size() {
    let (_, _, sample) = samples().into_iter().find(|s| s.0 == 3).unwrap();
    let mut output = vec![0; 1025];
    assert!(decode_zstd(sample, &mut output, 1024, false).is_err());
    for (at, xor) in [(4, 8), (5, 1), (sample.len() - 1, 1)] {
        let mut bad = sample.to_vec();
        bad[at] ^= xor;
        assert!(matches!(
            decode_zstd(&bad, &mut output, 1 << 20, false),
            Err(Error::CorruptedData(_))
        ));
    }
    assert!(decode_zstd(&[sample, sample].concat(), &mut output, 1 << 20, false).is_err());
    for cut in 0..sample.len() {
        assert!(decode_zstd(&sample[..cut], &mut output, 1 << 20, false).is_err());
    }
    // Same frame, but with an explicit 2304-byte window (including its mantissa).
    // The declared window must respect the EROFS limit before decoding.
    let explicit_window = [&sample[..4], &[0x44, 9], &sample[5..]].concat();
    // No content size; the explicit window is 2048 bytes.
    let unknown_size = [&sample[..4], &[4, 8], &sample[7..]].concat();
    for (frame, window, too_small) in [
        (sample, 2048, 1024),
        (explicit_window.as_slice(), 4096, 2048),
        (unknown_size.as_slice(), 2048, 1024),
    ] {
        decode_zstd(frame, &mut output, window, false).unwrap();
        assert_eq!(output, expected());
        for size in [1, 700, 1025] {
            let mut prefix = vec![0; size];
            decode_zstd(frame, &mut prefix, window, true).unwrap();
            assert_eq!(prefix, expected()[..size]);
            for partial in [false, true] {
                assert!(decode_zstd(frame, &mut prefix, too_small, partial).is_err());
            }
        }
        for size in [1024, 1026] {
            assert!(decode_zstd(frame, &mut vec![0; size], window, false).is_err());
        }
        // An unreferenced checksum need not be available for a partial extent.
        let mut prefix = [0; 700];
        decode_zstd(&frame[..frame.len() - 4], &mut prefix, window, true).unwrap();
        assert_eq!(prefix, [b'A'; 700]);
        let mut bad_checksum = frame.to_vec();
        *bad_checksum.last_mut().unwrap() ^= 1;
        assert!(decode_zstd(&bad_checksum, &mut output, window, false).is_err());
        assert!(decode_zstd(&[frame, &[0]].concat(), &mut output, window, false).is_err());
    }
    // Single-segment sizes must not allocate huge history or accept reserved
    // content sizes, even when only one output byte is requested.
    for size in [1u64 << 40, u64::MAX - 1, u64::MAX] {
        let oversized = [&sample[..4], &[0xe0], &size.to_le_bytes()].concat();
        for partial in [false, true] {
            assert!(decode_zstd(&oversized, &mut [0], 1 << 20, partial).is_err());
        }
    }
    // An explicitly encoded UNKNOWN sentinel is not an omitted content size.
    let sentinel = [
        &sample[..4],
        &[0xc4, 8],
        &u64::MAX.to_le_bytes(),
        &sample[7..],
    ]
    .concat();
    for partial in [false, true] {
        assert!(decode_zstd(&sentinel, &mut output, 2048, partial).is_err());
    }
    // A skippable frame is not an EROFS compressed data frame, even for no output.
    let skippable = [0x50, 0x2a, 0x4d, 0x18, 0, 0, 0, 0];
    for partial in [false, true] {
        assert!(decode_zstd(&skippable, &mut [], 1024, partial).is_err());
    }
}

#[cfg(feature = "zstd")]
#[test]
fn zstd_single_frame_boundaries_and_multiblock_prefixes() {
    // Unknown content size, 1 KiB window, five independently encoded RLE blocks.
    let mut frame = vec![0x28, 0xb5, 0x2f, 0xfd, 0, 0];
    let mut wanted = Vec::new();
    for i in 0..5 {
        let block = (1024u32 << 3) | 2 | u32::from(i == 4);
        frame.extend_from_slice(&block.to_le_bytes()[..3]);
        frame.push(b'A' + i);
        wanted.extend_from_slice(&[b'A' + i; 1024]);
    }
    let mut output = vec![0; wanted.len()];
    decode_zstd(&frame, &mut output, 1024, false).unwrap();
    assert_eq!(output, wanted);
    for (size, available) in [(1, 10), (1024, 10), (1537, 14), (5120, frame.len())] {
        let mut prefix = vec![0; size];
        decode_zstd(&frame[..available], &mut prefix, 1024, true).unwrap();
        assert_eq!(prefix, wanted[..size]);
        if available != frame.len() {
            assert!(decode_zstd(&frame[..available], &mut prefix, 1024, false).is_err());
        }
    }
    // A partial reference must not parse an unreferenced, corrupt suffix.
    let mut corrupt_suffix = frame[..10].to_vec();
    corrupt_suffix.extend_from_slice(&[7, 0, 0]); // Reserved block type.
    let mut prefix = [0; 1024];
    decode_zstd(&corrupt_suffix, &mut prefix, 1024, true).unwrap();
    assert_eq!(prefix, [b'A'; 1024]);
    for partial in [false, true] {
        assert!(decode_zstd(&corrupt_suffix, &mut [0; 1025], 1024, partial).is_err());
    }

    // Block limits still apply to the referenced prefix, not only full frames.
    for kind in [0, 1, 2, 3] {
        let mut oversized = frame[..6].to_vec();
        let header = (1025u32 << 3) | (kind << 1) | 1;
        oversized.extend_from_slice(&header.to_le_bytes()[..3]);
        oversized.extend_from_slice(&[b'A'; 1025]);
        for partial in [false, true] {
            assert!(decode_zstd(&oversized, &mut [0], 1024, partial).is_err());
        }
    }
    // Encoded size fits the window, but the compressed block expands to 1025 bytes.
    let (_, _, sample) = samples().into_iter().find(|s| s.0 == 3).unwrap();
    let oversized = [&sample[..4], &[0, 0], &sample[7..sample.len() - 4]].concat();
    assert!(decode_zstd(&oversized, &mut [0; 1025], 1024, false).is_err());
    assert!(decode_zstd(&oversized, &mut [0], 1024, true).is_err());

    for id in [0, 42] {
        let dictionary = [&sample[..4], &[0x65, id], &sample[5..]].concat();
        let result = decode_zstd(&dictionary, &mut [0; 1025], 2048, false);
        assert_eq!(result.is_ok(), id == 0);
        // Reject dictionary-dependent frames even when no data is requested.
        assert_eq!(
            decode_zstd(&dictionary, &mut [], 2048, true).is_ok(),
            id == 0
        );
    }

    let empty = zrip::compress(&[], 1).unwrap();
    decode_zstd(&empty, &mut [], 1024, false).unwrap();
    let skippable = [0x50, 0x2a, 0x4d, 0x18, 0, 0, 0, 0];
    for suffix in [empty.as_slice(), &skippable, frame.as_slice()] {
        let joined = [frame.as_slice(), suffix].concat();
        assert!(decode_zstd(&joined, &mut output, 1024, false).is_err());
        // Never continue a partial reference into a second frame.
        let mut too_long = vec![0; wanted.len() + 1];
        assert!(decode_zstd(&joined, &mut too_long, 1024, true).is_err());
        decode_zstd(&joined, &mut output, 1024, true).unwrap();
        assert_eq!(output, wanted);
    }
}

#[cfg(feature = "zstd")]
#[test]
fn zstd_mixed_blocks_and_empty_end() {
    let (_, _, sample) = samples().into_iter().find(|s| s.0 == 3).unwrap();
    // Unknown size, 2 KiB window, empty/raw/compressed/empty/RLE/empty blocks.
    let mut frame = vec![0x28, 0xb5, 0x2f, 0xfd, 0, 8, 0, 0, 0, 32, 0, 0];
    frame.extend_from_slice(b"head");
    let at = frame.len();
    frame.extend_from_slice(&sample[7..sample.len() - 4]);
    frame[at] &= !1;
    frame.extend_from_slice(&[0, 0, 0, 58, 0, 0, b'!', 1, 0, 0]);
    let wanted = [b"head", expected().as_slice(), b"!!!!!!!"].concat();
    let mut output = vec![0; wanted.len()];
    decode_zstd(&frame, &mut output, 2048, false).unwrap();
    assert_eq!(output, wanted);
    for size in [0, 1, 4, 5, 1024, 1029, 1030, wanted.len()] {
        let mut prefix = vec![0; size];
        decode_zstd(&frame, &mut prefix, 2048, true).unwrap();
        assert_eq!(prefix, wanted[..size]);
    }
    for cut in 1..=3 {
        let truncated = &frame[..frame.len() - cut];
        assert!(decode_zstd(truncated, &mut output, 2048, false).is_err());
        decode_zstd(truncated, &mut output, 2048, true).unwrap();
        assert_eq!(output, wanted);
    }
}

#[cfg(feature = "zstd")]
#[test]
fn zstd_native_multiblock_frame_preserves_history() {
    // Native libzstd level 3, windowLog=17, checksum enabled; four dependent blocks.
    let frame = [
        40, 181, 47, 253, 132, 56, 0, 64, 6, 0, 12, 1, 0, 200, 90, 115, 116, 100, 32, 109, 117,
        108, 116, 105, 45, 98, 108, 111, 99, 107, 32, 104, 105, 115, 116, 111, 114, 121, 10, 1, 0,
        145, 255, 115, 62, 199, 84, 0, 0, 16, 114, 121, 1, 0, 251, 255, 57, 192, 2, 84, 0, 0, 16,
        115, 116, 1, 0, 251, 255, 57, 192, 2, 69, 0, 0, 8, 32, 1, 0, 252, 159, 7, 66, 68, 253, 149,
        59,
    ];
    let wanted = b"Zstd multi-block history\n".repeat(16384);
    let mut output = vec![0; wanted.len()];
    decode_zstd(&frame, &mut output, 1 << 17, false).unwrap();
    assert_eq!(output, wanted);
    for (size, available) in [
        (1, 46),
        (131072, 46),
        (131073, 59),
        (262144, 59),
        (262145, 72),
        (393217, 83),
        (wanted.len(), 83),
    ] {
        let mut prefix = vec![0; size];
        decode_zstd(&frame[..available], &mut prefix, 1 << 17, true).unwrap();
        assert_eq!(prefix, wanted[..size]);
    }
    for cut in 0..frame.len() {
        assert!(decode_zstd(&frame[..cut], &mut output, 1 << 17, false).is_err());
    }
}

#[test]
fn plain_extent_mapping_and_interlaced_crop() {
    let data = image(samples()[0].0, &[]);
    assert!(matches!(
        plan(&data, 1030).unwrap(),
        BlockPlan::Direct {
            source: ReadSource::Device(0),
            offset: 4613,
            size: 470
        }
    ));
    let extent = EncodedExtent {
        source: ReadSource::Device(0),
        offset: 0,
        size: 8,
        decoded_size: 6,
        skip: 2,
        encoding: Encoding::Interlaced(6),
        partial: false,
        zero_padding: true,
    };
    assert_eq!(extent.decode(b"abcdefgh", usize::MAX).unwrap(), b"abcd");
    assert_eq!(extent.decode(b"abcdefgh", 2).unwrap(), b"ab");
    for (algorithm, _, payload) in enabled_samples() {
        let mut data = image(algorithm, payload);
        (&mut data[2088..]).put_u32_le(1325);
        data[1104] |= 0x10;
        data[2116] = 0x18; // Interlaced advise; the PLAIN inline tail stays unrotated.
        (&mut data[2114..]).put_u16_le(300);
        data[2152..2452].fill(b'C');
        check_image(&data, &[expected(), vec![b'C'; 300]].concat());
    }
}

#[cfg(codecs)]
#[test]
fn partial_references_stop_inside_literals_and_matches() {
    for (algorithm, encoding, payload) in enabled_samples() {
        let mut extent = EncodedExtent {
            source: ReadSource::Device(0),
            offset: 0,
            size: 512,
            decoded_size: 1,
            skip: 0,
            encoding,
            partial: true,
            zero_padding: true,
        };
        let input = padded(payload);
        let wanted = expected();
        for size in [1, 2, 699, 700, 701, 1020, 1024, 1025] {
            extent.decoded_size = size;
            assert_eq!(
                extent.decode(&input, usize::MAX).unwrap(),
                wanted[..size],
                "codec {algorithm}, prefix {size}"
            );
        }
        extent.decoded_size = 1026;
        assert!(extent.decode(&input, usize::MAX).is_err());
    }
}

fn check_image(data: &[u8], wanted: &[u8]) {
    let source = Source {
        data: SliceImage::new(data),
        reads: AtomicUsize::new(0),
        fail: AtomicBool::new(false),
    };
    let fs = crate::sync::EroFS::new(&source).unwrap();
    let inode = fs.get_inode(1).unwrap();
    let afs = ready(crate::r#async::EroFS::new(&source)).unwrap();
    let ainode = ready(afs.get_inode(1)).unwrap();
    crate::tests::check_read_at(
        &fs.open_inode_file(inode).unwrap(),
        &afs.open_inode_file(ainode).unwrap(),
        wanted,
    );
    for offset in (0..wanted.len()).step_by(113) {
        let size = (wanted.len() - offset).min(512);
        assert_eq!(
            &*fs.get_inode_block(&inode, offset as u64).unwrap(),
            &wanted[offset..offset + size]
        );
        assert_eq!(
            ready(afs.read_inode_block(&ainode, offset as u64)).unwrap(),
            wanted[offset..offset + size]
        );
    }
}

#[cfg(codecs)]
#[test]
fn multiple_blocks_inline_tails_and_nondefault_clusters() {
    for (algorithm, _, payload) in enabled_samples() {
        for compact in [false, true] {
            let mut data = image(algorithm, payload);
            data.resize(6144, 0);
            data[2080] = if compact { 6 } else { 2 };
            (&mut data[2088..]).put_u32_le(1025);
            data[2116] = if compact { 6 } else { 2 };
            data[2120..2152].fill(0);
            if compact {
                let mut fields = &mut data[2120..];
                fields.put_u16_le(0x1000);
                fields.put_u16_le(0x2000 | CBLKCNT | 2);
                fields.put_u32_le(8);
                fields.put_u16_le(0x2002);
            } else {
                data[2128] = 1;
                data[2132] = 8;
                data[2136] = 2;
                (&mut data[2140..]).put_u16_le(CBLKCNT | 2);
                data[2144] = 2;
                data[2148] = 2;
            }
            data[4096..5120].fill(0);
            data[5120 - payload.len()..5120].copy_from_slice(payload);
            check_image(&data, &expected());

            data[1104] |= 0x10;
            data[2116] |= 8;
            (&mut data[2114..]).put_u16_le(payload.len() as u16);
            let at = if compact { 2136 } else { 2152 };
            data[at..at + payload.len()].copy_from_slice(payload);
            check_image(&data, &expected());
        }
        let mut data = image(algorithm, payload);
        (&mut data[2088..]).put_u32_le(1025);
        data[2119] = 2; // 2 KiB logical cluster in a 512-byte filesystem.
        data.resize(8192, 0);
        data[4096..6144].fill(0);
        data[6144 - payload.len()..6144].copy_from_slice(payload);
        check_image(&data, &expected());
    }
}

#[cfg(codecs)]
#[test]
fn extent_record_sizes_holes_and_partial_references() {
    for (algorithm, _, payload) in enabled_samples() {
        for bits in 0..4 {
            let mut data = image(algorithm, payload);
            let record_size = 4usize << bits;
            (&mut data[2088..]).put_u32_le(1536);
            data[2112..2240].fill(0);
            data[2116] = 1 | (bits << 1);
            if bits >= 2 {
                data[2112] = 3;
            }
            let mut at = 2120usize.next_multiple_of(record_size);
            if bits == 0 {
                (&mut data[at..]).put_u64_le(4096);
                at += 8;
            }
            // Two references to prefixes of the same payload, followed by a hole.
            // Four-byte records use consecutive physical locations instead.
            for index in 0..3 {
                let pos = at + index * record_size;
                let plen = if index == 2 {
                    0
                } else {
                    512 | (1 << 27) | ((u32::from(algorithm) + 1) << 28)
                };
                (&mut data[pos..]).put_u32_le(plen);
                if bits >= 1 {
                    (&mut data[pos + 4..]).put_u32_le(4096);
                }
                if bits >= 2 {
                    (&mut data[pos + 12..]).put_u32_le(index as u32 * 512);
                }
            }
            data[4608..5120].copy_from_slice(&padded(payload));
            check_image(&data, &[vec![b'A'; 1024], vec![0; 512]].concat());
        }
    }
}

#[cfg(feature = "lz4")]
#[test]
fn legacy_lz4_uses_trailing_padding() {
    let (_, encoding, payload) = samples().into_iter().find(|s| s.0 == 0).unwrap();
    let mut input = vec![0; 512];
    input[..payload.len()].copy_from_slice(payload);
    let extent = EncodedExtent {
        source: ReadSource::Device(0),
        offset: 0,
        size: 512,
        decoded_size: 1025,
        skip: 0,
        encoding,
        partial: false,
        zero_padding: false,
    };
    assert_eq!(extent.decode(&input, usize::MAX).unwrap(), expected());
    for bad in [&[0, 0, 0][..], &[15, 1, 0, 255][..], &[0xf0, 255][..]] {
        assert!(decode_lz4_prefix(bad, &mut [0; 512]).is_err());
    }
    let mut data = image(0, payload);
    data[1104] &= !1;
    data[4096..4608].copy_from_slice(&input);
    check_image(&data, &[expected(), vec![b'C'; 475]].concat());
}

#[test]
fn advanced_metadata_limits_and_invalid_ranges() {
    let (algorithm, _, payload) = samples().remove(0);
    let mut data = image(algorithm, payload);
    data[2118] = 15; // Must not wrap (algorithm + 1) into the PLAIN format.
    assert!(plan(&data, 0).is_err());
    data[2118] = algorithm;
    data[2116] = 8;
    (&mut data[2114..]).put_u16_le(500);
    assert!(plan(&data, 1025).is_err()); // Missing superblock feature.
    data[1104] |= 0x10;
    assert!(plan(&data, 1025).is_err()); // Crosses the metadata block boundary.
    data[2116] |= 0x20;
    assert!(plan(&data, 1025).is_err()); // Inline and fragment are exclusive.

    data[2112..2160].fill(0);
    data[2112] = 1;
    data[2116] = 5; // One 16-byte extent record.
    for plen in [0x20_0000, MAX_ENCODED_SIZE as u32 + 1] {
        (&mut data[2128..]).put_u32_le(plen | ((u32::from(algorithm) + 1) << 28));
        assert!(plan(&data, 0).is_err());
    }
    (&mut data[2128..]).put_u32_le(512 | ((u32::from(algorithm) + 1) << 28));
    data[2132..2140].fill(255);
    assert!(matches!(plan(&data, 0), Err(Error::Overflow(_))));
    data[2112] = 0;
    assert!(plan(&data, 0).is_err());
}

#[test]
fn wide_extent_addresses_and_large_holes() {
    for (algorithm, _, payload) in samples() {
        let mut data = image(algorithm, payload);
        data[2080..2272].fill(0);
        data[2080] = 3; // Extended inode, Full indexes.
        (&mut data[2084..]).put_u16_le(0o100644);
        (&mut data[2088..]).put_u64_le((1 << 32) + 1025);
        data[2144] = 2; // Two 32-byte records; the first is a 4 GiB hole.
        data[2148] = 7;
        let mut fields = &mut data[2208..];
        fields.put_u32_le(512 | ((u32::from(algorithm) + 1) << 28));
        fields.put_u64_le((1 << 40) + 4096);
        fields.put_u64_le(1 << 32);
        assert!(matches!(
            plan(&data, 0).unwrap(),
            BlockPlan::Hole { size: 512 }
        ));
        assert!(matches!(
            plan(&data, (1 << 32) - 1).unwrap(),
            BlockPlan::Hole { size: 1 }
        ));
        let BlockPlan::Encoded(extent) = plan(&data, (1 << 32) + 700).unwrap() else {
            panic!("encoded extent expected")
        };
        assert_eq!((extent.offset, extent.skip), ((1 << 40) + 4096, 700));
        if extent.encoding.require_enabled().is_ok() {
            assert_eq!(
                extent.decode(&padded(payload), usize::MAX).unwrap(),
                expected()[700..]
            );
        }
    }
}

#[test]
fn compressed_symlinks_use_the_same_mapping_in_both_executors() {
    let wanted = [expected(), vec![b'C'; 475]].concat();
    for (algorithm, _, payload) in enabled_samples() {
        let mut data = image(algorithm, payload);
        (&mut data[2084..]).put_u16_le(0o120777);
        let source = Source {
            data: SliceImage::new(&data),
            reads: AtomicUsize::new(0),
            fail: AtomicBool::new(false),
        };
        let fs = crate::EroFS::new(&source).unwrap();
        let afs = ready(crate::r#async::EroFS::new(&source)).unwrap();
        assert_eq!(
            fs.read_link_inode(fs.get_inode(1).unwrap())
                .unwrap()
                .as_bytes(),
            wanted
        );
        assert_eq!(
            ready(afs.read_link_inode(ready(afs.get_inode(1)).unwrap()))
                .unwrap()
                .as_bytes(),
            wanted
        );
    }
}

#[test]
fn compact_nondefault_cluster_pack_regions_use_filesystem_blocks() {
    let (core, mut inode) = metadata(&image(0, &[]));
    inode.data = InodeData::CompressedCompact;
    inode.data_size = 24 * 1024;
    let layout = Index::new(&core, &inode, 0, &[0, 0, 0, 0, 1, 0, 0, 1]).unwrap();
    assert_eq!(layout.count, 24);
    assert_eq!(layout.pack(23).unwrap(), (64, 1, 32));
    assert_eq!(layout.end, 96);
}

#[cfg(codecs)]
#[test]
fn packed_fragments_are_bounded_and_cannot_recurse() {
    for (algorithm, _, payload) in enabled_samples() {
        let mut data = image(algorithm, payload);
        data.resize(6144, 0);
        data[1104] |= 0x20;
        (&mut data[1120..]).put_u64_le(16);
        // The packed inode is itself compressed. Reference an interior range.
        let packed = data[2080..2152].to_vec();
        data[2560..2632].copy_from_slice(&packed);
        (&mut data[2088..]).put_u32_le(325);
        (&mut data[2112..]).put_u64_le((1 << 63) | 700);
        check_image(&data, &vec![b'B'; 325]);
        let mut short_extents = data.clone();
        (&mut short_extents[2088..]).put_u32_le(837);
        short_extents[2112..2144].fill(0);
        short_extents[2116] = 0x21; // Four-byte extents: a hole, then a fragment.
        (&mut short_extents[2120..]).put_u64_le(u64::MAX);
        (&mut short_extents[2132..]).put_u32_le(700);
        check_image(&short_extents, &[vec![0; 512], vec![b'B'; 325]].concat());

        // A Full-index fragment can use HEAD2 and a zero block-count marker
        // even without BIG_PCLUSTER_2 (native mkfs uses this for non-LZ4).
        (&mut data[2088..]).put_u32_le(1025);
        data[2112..2120].fill(0);
        data[2116] = 0x22;
        data[2128] = 3;
        data[2132..2136].fill(0);
        (&mut data[2140..]).put_u16_le(CBLKCNT);
        data[2144] = 2;
        data[2146] = 0;
        (&mut data[2148..]).put_u32_le(2);
        check_image(&data, &expected());
        (&mut data[2088..]).put_u32_le(325);
        (&mut data[2112..]).put_u64_le((1 << 63) | 1499);
        let fs = crate::sync::EroFS::new(SliceImage::new(&data)).unwrap();
        assert!(fs.get_inode_data(&fs.get_inode(1).unwrap(), 0).is_err());
        (&mut data[2112..]).put_u64_le(1 << 63);
        (&mut data[2592..]).put_u64_le(1 << 63);
        let fs = crate::sync::EroFS::new(SliceImage::new(&data)).unwrap();
        assert!(fs.get_inode_data(&fs.get_inode(1).unwrap(), 0).is_err());
    }
}

#[cfg(codecs)]
#[test]
fn sync_async_block_assembly_cache_and_retry_contracts() {
    let wanted = [expected(), vec![b'C'; 475]].concat();
    for (algorithm, _, payload) in enabled_samples() {
        for fragment in [false, true] {
            let mut data = image(algorithm, payload);
            if fragment {
                data[1104] |= 0x20;
                (&mut data[1120..]).put_u64_le(16);
                let packed = data[2080..2152].to_vec();
                data[2560..2632].copy_from_slice(&packed);
                (&mut data[2112..]).put_u64_le(1 << 63);
            }
            let source = Source {
                data: SliceImage::new(&data),
                reads: AtomicUsize::new(0),
                fail: AtomicBool::new(false),
            };
            let fs = crate::sync::EroFS::new(&source).unwrap();
            let inode = fs.get_inode(1).unwrap();
            let afs = ready(crate::r#async::EroFS::new(&source)).unwrap();
            let ainode = ready(afs.get_inode(1)).unwrap();
            for offset in [0, 512, 1024] {
                let expected = &wanted[offset..(offset + 512).min(wanted.len())];
                assert_eq!(
                    &*fs.get_inode_block(&inode, offset as u64).unwrap(),
                    expected
                );
                assert_eq!(
                    ready(afs.read_inode_block(&ainode, offset as u64)).unwrap(),
                    expected
                );
            }
            let mut file = fs.open_inode_file(inode).unwrap();
            let mut afile = afs.open_inode_file(ainode).unwrap();
            source.fail.store(true, Relaxed);
            let reads = source.reads.load(Relaxed);
            assert_eq!(file.read(&mut []).unwrap(), 0);
            assert_eq!(ready(afile.read(&mut [])).unwrap(), 0);
            assert_eq!(source.reads.load(Relaxed), reads);
            let mut buf = [0; 7];
            assert!(file.read(&mut buf).is_err());
            assert!(ready(afile.read(&mut buf)).is_err());
            source.fail.store(false, Relaxed);
            assert_eq!(file.read(&mut buf).unwrap(), 7);
            assert_eq!(buf, wanted[..7]);
            assert_eq!(ready(afile.read(&mut buf)).unwrap(), 7);
            assert_eq!(buf, wanted[..7]);
            source.fail.store(true, Relaxed);
            let reads = source.reads.load(Relaxed);
            let mut buf = [0; 1018];
            assert_eq!(file.read(&mut buf).unwrap(), 1018);
            assert_eq!(buf, wanted[7..1025]);
            assert_eq!(ready(afile.read(&mut buf)).unwrap(), 1018);
            assert_eq!(buf, wanted[7..1025]);
            assert_eq!(source.reads.load(Relaxed), reads);
            assert!(file.read(&mut buf).is_err());
            assert!(ready(afile.read(&mut buf)).is_err());
            source.fail.store(false, Relaxed);
            assert_eq!(file.read(&mut buf).unwrap(), 475);
            assert_eq!(buf[..475], wanted[1025..]);
            assert_eq!(ready(afile.read(&mut buf)).unwrap(), 475);
            assert_eq!(buf[..475], wanted[1025..]);
            source.fail.store(true, Relaxed);
            let reads = source.reads.load(Relaxed);
            assert_eq!(file.read(&mut buf).unwrap(), 0);
            assert_eq!(ready(afile.read(&mut buf)).unwrap(), 0);
            assert_eq!(source.reads.load(Relaxed), reads);
        }
    }
}
