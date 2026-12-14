//! Test image builders for FileVault-encrypted APFS containers.

use crate::crypto::encrypt_xts_block;
use crate::keybag::encode::{encode_encrypted_keybag, encode_kek_der, encode_vek_der};
use crate::obj::{OBJ_ENCRYPTED, fletcher64, ty};
use crate::records::jty;

const BS: usize = 4096;

fn stamp_cksum(blk: &mut [u8], oid: u64, xid: u64, o_type: u32, subtype: u32) {
    blk[8..16].copy_from_slice(&oid.to_le_bytes());
    blk[16..24].copy_from_slice(&xid.to_le_bytes());
    blk[24..28].copy_from_slice(&o_type.to_le_bytes());
    blk[28..32].copy_from_slice(&subtype.to_le_bytes());
    let c = fletcher64(blk);
    blk[..8].copy_from_slice(&c.to_le_bytes());
}

fn build_btree_leaf(
    oid: u64,
    xid: u64,
    subtype: u32,
    fixed: Option<(u32, u32)>,
    entries: &[(&[u8], &[u8])],
) -> Vec<u8> {
    let mut blk = vec![0u8; BS];
    let mut flags: u16 = 0x1 | 0x2; // BTNODE_ROOT | BTNODE_LEAF
    if fixed.is_some() {
        flags |= 0x4;
    }
    let toc_entries_len = entries.len() * if fixed.is_some() { 4 } else { 8 };
    blk[32..34].copy_from_slice(&flags.to_le_bytes());
    blk[34..36].copy_from_slice(&0u16.to_le_bytes()); // level 0
    blk[36..40].copy_from_slice(&(entries.len() as u32).to_le_bytes());
    blk[40..42].copy_from_slice(&0u16.to_le_bytes()); // toc_off
    blk[42..44].copy_from_slice(&(toc_entries_len as u16).to_le_bytes());

    let keys_base = 56 + toc_entries_len;
    let vals_end = BS - 40; // btree_info_t at end of root node
    let mut key_cur = 0usize;
    let mut val_cur = vals_end;

    for (idx, (k, v)) in entries.iter().enumerate() {
        val_cur -= v.len();
        blk[val_cur..val_cur + v.len()].copy_from_slice(v);
        blk[keys_base + key_cur..keys_base + key_cur + k.len()].copy_from_slice(k);

        let val_rel = (vals_end - val_cur) as u16; // offset downwards from vals_end
        if fixed.is_some() {
            let te = 56 + idx * 4;
            blk[te..te + 2].copy_from_slice(&(key_cur as u16).to_le_bytes());
            blk[te + 2..te + 4].copy_from_slice(&val_rel.to_le_bytes());
        } else {
            let te = 56 + idx * 8;
            blk[te..te + 2].copy_from_slice(&(key_cur as u16).to_le_bytes());
            blk[te + 2..te + 4].copy_from_slice(&(k.len() as u16).to_le_bytes());
            blk[te + 4..te + 6].copy_from_slice(&val_rel.to_le_bytes());
            blk[te + 6..te + 8].copy_from_slice(&(v.len() as u16).to_le_bytes());
        }
        key_cur += k.len();
    }

    // `btree_info_t` in last 40 bytes (flags, node_size, key_size, val_size, ..., node_count)
    let info_off = BS - 40;
    blk[info_off + 4..info_off + 8].copy_from_slice(&(BS as u32).to_le_bytes());
    if let Some((ks, vs)) = fixed {
        blk[info_off + 8..info_off + 12].copy_from_slice(&ks.to_le_bytes());
        blk[info_off + 12..info_off + 16].copy_from_slice(&vs.to_le_bytes());
    }
    blk[info_off + 32..info_off + 40].copy_from_slice(&1u64.to_le_bytes());

    let o_type = 0x4000_0000 | ty::BTREE;
    stamp_cksum(&mut blk, oid, xid, o_type, subtype);
    blk
}

fn jkey(id: u64, ty_code: u8) -> u64 {
    (u64::from(ty_code) << 60) | (id & 0x0FFF_FFFF_FFFF_FFFF)
}

/// Build a complete synthetic FileVault-encrypted APFS container holding `file_name`
/// with `file_data`, unlockable by both `password` and 24-char `recovery_key`.
pub fn build_filevault_container(file_name: &str, file_data: &[u8], password: &str, recovery_key: &str) -> Vec<u8> {
    let data_blocks = (file_data.len().max(1)).div_ceil(BS);
    let total_blocks = 12 + data_blocks + 4;
    let mut disk = vec![0u8; total_blocks * BS];

    let nx_uuid: [u8; 16] = *b"NX-CONTAINER-UID";
    let vol_uuid: [u8; 16] = *b"APFS-VOL-UUID-01";
    let kek_uuid_pw: [u8; 16] = *b"KEK-SLOT-PASS-01";
    let kek_uuid_rk: [u8; 16] = *b"KEK-SLOT-RECV-02";

    let kek_pw = [0x11u8; 16];
    let kek_rk = [0x22u8; 16];
    let vek_raw: [u8; 32] = [
        0x31, 0x32, 0x33, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3A, 0x3B, 0x3C, 0x3D, 0x3E, 0x3F, 0x40, 0x41, 0x42,
        0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49, 0x4A, 0x4B, 0x4C, 0x4D, 0x4E, 0x4F, 0x50,
    ];

    // Block 0: NXSB container superblock
    let mut nxsb = vec![0u8; BS];
    nxsb[32..36].copy_from_slice(b"NXSB");
    nxsb[36..40].copy_from_slice(&(BS as u32).to_le_bytes());
    nxsb[40..48].copy_from_slice(&(total_blocks as u64).to_le_bytes());
    nxsb[72..88].copy_from_slice(&nx_uuid);
    nxsb[104..108].copy_from_slice(&1u32.to_le_bytes()); // xp_desc_blocks
    nxsb[108..112].copy_from_slice(&1u32.to_le_bytes()); // xp_data_blocks
    nxsb[112..120].copy_from_slice(&1u64.to_le_bytes()); // xp_desc_base
    nxsb[120..128].copy_from_slice(&6u64.to_le_bytes()); // xp_data_base
    nxsb[136..140].copy_from_slice(&0u32.to_le_bytes()); // xp_desc_index
    nxsb[140..144].copy_from_slice(&1u32.to_le_bytes()); // xp_desc_len
    nxsb[152..160].copy_from_slice(&10u64.to_le_bytes()); // spaceman_oid
    nxsb[160..168].copy_from_slice(&4u64.to_le_bytes()); // omap_oid
    nxsb[180..184].copy_from_slice(&1u32.to_le_bytes()); // max_file_systems
    nxsb[184..192].copy_from_slice(&100u64.to_le_bytes()); // fs_oids[0]
    nxsb[1296..1304].copy_from_slice(&2u64.to_le_bytes()); // keylocker paddr = 2
    nxsb[1304..1312].copy_from_slice(&1u64.to_le_bytes()); // keylocker blocks = 1
    stamp_cksum(&mut nxsb, 1, 1, 0x8000_0000 | ty::NX_SUPERBLOCK, 0);
    disk[0..BS].copy_from_slice(&nxsb);

    // Block 1: Checkpoint map (ephemeral spaceman oid 10 -> block 6)
    let mut cpmap = vec![0u8; BS];
    cpmap[36..40].copy_from_slice(&1u32.to_le_bytes());
    cpmap[40..44].copy_from_slice(&(0x8000_0000 | ty::SPACEMAN).to_le_bytes());
    cpmap[64..72].copy_from_slice(&10u64.to_le_bytes()); // oid
    cpmap[72..80].copy_from_slice(&6u64.to_le_bytes()); // paddr
    stamp_cksum(&mut cpmap, 2, 1, 0x4000_0000 | ty::CHECKPOINT_MAP, 0);
    disk[BS..2 * BS].copy_from_slice(&cpmap);

    // Block 2: Container Keybag (`paddr=2`), encrypted with `nx_uuid`
    let vek_blob_pw = encode_vek_der(&kek_uuid_pw, &kek_pw, &vek_raw).unwrap_or_default();
    let vek_blob_rk = encode_vek_der(&kek_uuid_rk, &kek_rk, &vek_raw).unwrap_or_default();
    let mut vol_kb_prange = Vec::new();
    vol_kb_prange.extend(3u64.to_le_bytes());
    vol_kb_prange.extend(1u64.to_le_bytes());
    let container_kb = encode_encrypted_keybag(
        2,
        BS,
        &nx_uuid,
        &[(vol_uuid, 2, vek_blob_pw), (vol_uuid, 2, vek_blob_rk), (vol_uuid, 3, vol_kb_prange)],
    );
    disk[2 * BS..3 * BS].copy_from_slice(&container_kb);

    // Block 3: Volume Keybag (`paddr=3`), encrypted with `vol_uuid`
    let kek_blob_pw = encode_kek_der(&kek_uuid_pw, password, b"SaltValuePass001", 10, &kek_pw).unwrap_or_default();
    let kek_blob_rk = encode_kek_der(&kek_uuid_rk, recovery_key, b"SaltValuePRK0002", 10, &kek_rk).unwrap_or_default();
    let volume_kb =
        encode_encrypted_keybag(3, BS, &vol_uuid, &[(kek_uuid_pw, 3, kek_blob_pw), (kek_uuid_rk, 3, kek_blob_rk)]);
    disk[3 * BS..4 * BS].copy_from_slice(&volume_kb);

    // Block 4 & 5: Container OMAP (oid 100, xid 1 -> paddr 7)
    let mut comap = vec![0u8; BS];
    comap[48..56].copy_from_slice(&5u64.to_le_bytes()); // tree_oid = physical block 5
    stamp_cksum(&mut comap, 4, 1, 0x4000_0000 | ty::OMAP, 0);
    disk[4 * BS..5 * BS].copy_from_slice(&comap);

    let mut c_k = [0u8; 16];
    c_k[..8].copy_from_slice(&100u64.to_le_bytes());
    c_k[8..16].copy_from_slice(&1u64.to_le_bytes());
    let mut c_v = [0u8; 16];
    c_v[8..16].copy_from_slice(&7u64.to_le_bytes());
    let c_tree = build_btree_leaf(5, 1, ty::OMAP, Some((16, 16)), &[(&c_k, &c_v)]);
    disk[5 * BS..6 * BS].copy_from_slice(&c_tree);

    // Block 6: Minimal SPACEMAN (chunk_count = 1, cib_count = 1, chunk bitmap addr = 0 -> free)
    let mut sm = vec![0u8; BS];
    sm[32..36].copy_from_slice(&(BS as u32).to_le_bytes());
    sm[36..40].copy_from_slice(&(BS as u32 * 8).to_le_bytes()); // per_chunk
    sm[56..64].copy_from_slice(&1u64.to_le_bytes()); // chunk_count
    sm[64..68].copy_from_slice(&1u32.to_le_bytes()); // cib_count
    sm[80..84].copy_from_slice(&128u32.to_le_bytes()); // addr_off
    sm[128..136].copy_from_slice(&11u64.to_le_bytes()); // cib block at 11
    stamp_cksum(&mut sm, 10, 1, 0x8000_0000 | ty::SPACEMAN, 0);
    disk[6 * BS..7 * BS].copy_from_slice(&sm);

    let mut cib = vec![0u8; BS];
    cib[36..40].copy_from_slice(&1u32.to_le_bytes()); // 1 chunk entry
    cib[40 + 8..40 + 16].copy_from_slice(&0u64.to_le_bytes()); // start block 0
    cib[40 + 16..40 + 20].copy_from_slice(&(total_blocks as u32).to_le_bytes());
    cib[40 + 24..40 + 32].copy_from_slice(&0u64.to_le_bytes()); // bm_addr = 0 (unallocated bitmap)
    stamp_cksum(&mut cib, 11, 1, 0x4000_0000 | ty::SPACEMAN_CIB, 0);
    disk[11 * BS..12 * BS].copy_from_slice(&cib);

    // Block 7: APSB volume superblock (FileVault encrypted: fs_flags = 0!)
    let mut apsb = vec![0u8; BS];
    apsb[32..36].copy_from_slice(b"APSB");
    apsb[128..136].copy_from_slice(&8u64.to_le_bytes()); // omap_oid = block 8
    apsb[136..144].copy_from_slice(&200u64.to_le_bytes()); // root_tree_oid = 200
    apsb[184..192].copy_from_slice(&1u64.to_le_bytes()); // file_count = 1
    apsb[240..256].copy_from_slice(&vol_uuid);
    apsb[264..272].copy_from_slice(&0u64.to_le_bytes()); // fs_flags = 0 (encrypted!)
    apsb[704..711].copy_from_slice(b"MacData");
    stamp_cksum(&mut apsb, 100, 1, ty::FS, 0);
    disk[7 * BS..8 * BS].copy_from_slice(&apsb);

    // Block 8 & 9: Volume OMAP pointing (oid=200, xid=1) -> { flags: OMAP_VAL_ENCRYPTED (0x4), paddr: 10 }
    let mut vomap = vec![0u8; BS];
    vomap[48..56].copy_from_slice(&9u64.to_le_bytes());
    stamp_cksum(&mut vomap, 8, 1, 0x4000_0000 | ty::OMAP, 0);
    disk[8 * BS..9 * BS].copy_from_slice(&vomap);

    let mut v_k = [0u8; 16];
    v_k[..8].copy_from_slice(&200u64.to_le_bytes());
    v_k[8..16].copy_from_slice(&1u64.to_le_bytes());
    let mut v_v = [0u8; 16];
    v_v[..4].copy_from_slice(&0x4u32.to_le_bytes()); // OMAP_VAL_ENCRYPTED
    v_v[8..16].copy_from_slice(&10u64.to_le_bytes());
    let v_tree = build_btree_leaf(9, 1, ty::OMAP, Some((16, 16)), &[(&v_k, &v_v)]);
    disk[9 * BS..10 * BS].copy_from_slice(&v_tree);

    // Block 10: Volume FSTREE root leaf, AES-128-XTS encrypted with `vek_raw`
    // Records sorted cleanly by key order (inode 2, inode 16, extent 16, drec 2/file_name)
    let k_root_ino = jkey(2, jty::INODE).to_le_bytes();
    let mut v_root_ino = vec![0u8; 92];
    v_root_ino[0..8].copy_from_slice(&1u64.to_le_bytes()); // parent
    v_root_ino[8..16].copy_from_slice(&2u64.to_le_bytes()); // private_id
    v_root_ino[80..82].copy_from_slice(&0o040755u16.to_le_bytes()); // S_IFDIR

    let k_file_ino = jkey(16, jty::INODE).to_le_bytes();
    let mut v_file_ino = vec![0u8; 96 + 4 + 8];
    v_file_ino[0..8].copy_from_slice(&2u64.to_le_bytes()); // parent = 2
    v_file_ino[8..16].copy_from_slice(&16u64.to_le_bytes()); // private_id = 16
    v_file_ino[80..82].copy_from_slice(&0o100644u16.to_le_bytes()); // S_IFREG
    v_file_ino[92..94].copy_from_slice(&1u16.to_le_bytes()); // 1 xfield
    v_file_ino[94..96].copy_from_slice(&8u16.to_le_bytes()); // used
    v_file_ino[96] = 8; // INO_EXT_TYPE_DSTREAM
    v_file_ino[98..100].copy_from_slice(&8u16.to_le_bytes());
    v_file_ino[100..108].copy_from_slice(&(file_data.len() as u64).to_le_bytes());

    let mut k_ext = Vec::with_capacity(16);
    k_ext.extend(jkey(16, jty::FILE_EXTENT).to_le_bytes());
    k_ext.extend(0u64.to_le_bytes());
    let mut v_ext = Vec::with_capacity(24);
    v_ext.extend(((data_blocks * BS) as u64).to_le_bytes());
    v_ext.extend(12u64.to_le_bytes()); // phys = block 12
    v_ext.extend(0u64.to_le_bytes());

    let mut name_nul = file_name.as_bytes().to_vec();
    name_nul.push(0);
    let mut k_drec = Vec::with_capacity(10 + name_nul.len());
    k_drec.extend(jkey(2, jty::DIR_REC).to_le_bytes());
    k_drec.extend((name_nul.len() as u16).to_le_bytes());
    k_drec.extend(&name_nul);
    let mut v_drec = vec![0u8; 18];
    v_drec[0..8].copy_from_slice(&16u64.to_le_bytes());
    v_drec[16..18].copy_from_slice(&8u16.to_le_bytes()); // DT_REG

    let mut fs_leaf = build_btree_leaf(
        200,
        1,
        ty::FSTREE,
        None,
        &[(&k_root_ino, &v_root_ino), (&k_file_ino, &v_file_ino), (&k_ext, &v_ext), (&k_drec, &v_drec)],
    );
    // Mark OBJ_ENCRYPTED flag in header + update checksum, then encrypt block 10 with VEK!
    let mut o_type = crate::le32(&fs_leaf, 24).unwrap_or(0);
    o_type |= OBJ_ENCRYPTED;
    fs_leaf[24..28].copy_from_slice(&o_type.to_le_bytes());
    let cksum = fletcher64(&fs_leaf);
    fs_leaf[..8].copy_from_slice(&cksum.to_le_bytes());
    encrypt_xts_block(&vek_raw, &mut fs_leaf, 10 * (BS as u64 / 512));
    disk[10 * BS..11 * BS].copy_from_slice(&fs_leaf);

    // Block 12..: Encrypted file payload
    let mut payload = vec![0u8; data_blocks * BS];
    payload[..file_data.len()].copy_from_slice(file_data);
    encrypt_xts_block(&vek_raw, &mut payload, 12 * (BS as u64 / 512));
    disk[12 * BS..12 * BS + payload.len()].copy_from_slice(&payload);

    disk
}
