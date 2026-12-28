//! Light for new chunks, over buffers the server fills. See `oxide_light::raw`.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::slice::from_raw_parts;

use oxide_light::raw::{light_raw, Request, BLOCK_INTS};
use oxide_light::{Kind, LightTable, Props};

/// Bytes per state in `oxide_light_table`: emission, dampening, whether its shape matters, 0, then
/// six u16 mask ids (down, up, north, south, west, east).
const STATE_BYTES: usize = 16;

/// The light properties of every block state, by the id the caller uses for it. `masks` holds four
/// u64 per 16x16 face; masks 0 and 1 must be the empty and the full face. Null if they are not, or
/// a state names a mask that is not there. Never freed: a server has one.
///
/// # Safety
/// `states` must be readable for `state_count * 16` bytes and `masks` for `mask_count * 4` u64.
#[no_mangle]
pub unsafe extern "C" fn oxide_light_table(
    states: *const u8,
    state_count: usize,
    masks: *const u64,
    mask_count: usize,
) -> *const LightTable {
    if states.is_null() || masks.is_null() || mask_count < 2 || state_count > 1 << 16 {
        return std::ptr::null();
    }
    let masks: Vec<[u64; 4]> = from_raw_parts(masks, mask_count * 4)
        .chunks_exact(4)
        .map(|m| [m[0], m[1], m[2], m[3]])
        .collect();
    let props: Vec<Props> = from_raw_parts(states, state_count * STATE_BYTES)
        .chunks_exact(STATE_BYTES)
        .map(|s| Props {
            emission: s[0].min(15),
            dampening: s[1].min(15),
            shaped: s[2] != 0,
            faces: std::array::from_fn(|f| u16::from_ne_bytes([s[4 + f * 2], s[5 + f * 2]])),
        })
        .collect();
    let known = |p: &Props| p.faces.iter().all(|f| (*f as usize) < mask_count);
    if masks[0] != [0; 4] || masks[1] != [u64::MAX; 4] || !props.iter().all(known) {
        return std::ptr::null();
    }
    Box::into_raw(Box::new(LightTable::new(props, masks)))
}

/// Lights the middle of a 3x3 of chunks for one kind of light (0 block, 1 sky). The buffers are
/// `oxide_light::raw::Request`'s, for `sections` block sections. Returns 1 when done, 0 when the
/// caller must light this chunk itself; nothing it needs has changed then.
///
/// # Safety
/// `table` must come from `oxide_light_table`. The buffers must be aligned, not overlap, and hold
/// `9 * sections * 4` ints, `states_len`, `words_len`, `9 * (sections + 2)` ints and
/// `9 * (sections + 2) * 2048` bytes.
#[no_mangle]
pub unsafe extern "C" fn oxide_light_chunk(
    table: *const LightTable,
    kind: i32,
    sections: i32,
    air: i32,
    blocks: *const i32,
    states: *const u16,
    states_len: usize,
    words: *const u64,
    words_len: usize,
    light: *mut i32,
    nibbles: *mut u8,
) -> i32 {
    let (Ok(sections), Ok(air)) = (usize::try_from(sections), u16::try_from(air)) else {
        return 0;
    };
    let null = blocks.is_null() || states.is_null() || words.is_null();
    if table.is_null() || null || light.is_null() || nibbles.is_null() || sections > 256 {
        return 0;
    }
    let layers = 9 * (sections + 2);
    let request = Request {
        kind: if kind == 1 { Kind::Sky } else { Kind::Block },
        sections,
        air,
        blocks: from_raw_parts(blocks, 9 * sections * BLOCK_INTS),
        states: from_raw_parts(states, states_len),
        words: from_raw_parts(words, words_len),
        light: std::slice::from_raw_parts_mut(light, layers),
        nibbles: std::slice::from_raw_parts_mut(nibbles, layers * 2048),
    };
    catch_unwind(AssertUnwindSafe(|| light_raw(&*table, request)))
        .is_ok_and(|done| done.is_some())
        .into()
}
