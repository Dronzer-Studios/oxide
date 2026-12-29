//! Lights one chunk straight out of, and back into, buffers the server fills.
//!
//! The server copies its 3x3 of chunks in as it stores them -- packed blocks, 4-bit light -- so
//! nothing is unpacked unless light goes there.

use std::cell::RefCell;

use crate::{light_into, Blocks, Kind, Layer, LightSection, LightTable, Packed, Queue, Section};
use crate::{CELLS, STEP};

/// Ints per block section in [`Request::blocks`]: the state of a uniform section or the offset of
/// its palette in `states`, the palette's length (0: cells hold states themselves), the offset of
/// its words, and the bits per cell (0: uniform; -1: the chunk is not there).
pub const BLOCK_INTS: usize = 4;

/// What a light section holds, in [`Request::light`].
pub mod light {
    /// No light stored: reads as full daylight for sky, dark for block light.
    pub const ABSENT: i32 = 0;
    pub const DARK: i32 = 1;
    pub const DATA: i32 = 2;
    /// Written back: the section's nibbles changed.
    pub const CHANGED: i32 = 3;
    /// Written back: every cell became 15; the nibbles were not written.
    pub const FULL: i32 = 4;
    /// The chunk is not lit yet.
    pub const UNLIT: i32 = -1;
}

const NIBBLES: usize = CELLS / 2;

pub struct Request<'a> {
    pub kind: Kind,
    /// Block sections per chunk. Light has one more at each end.
    pub sections: usize,
    pub air: u16,
    /// `[chunk][section][BLOCK_INTS]`, chunks at `z * 3 + x`.
    pub blocks: &'a [i32],
    pub states: &'a [u16],
    pub words: &'a [u64],
    /// `[chunk][light section]`; see [`light`]. The middle chunk's are `ABSENT` or `DARK`.
    pub light: &'a mut [i32],
    /// `[chunk][light section][2048]`.
    pub nibbles: &'a mut [u8],
}

thread_local! {
    static QUEUE: RefCell<Queue> = RefCell::default();
}

/// Lights the middle chunk and raises its lit neighbours. `None` if the request does not hang
/// together or light had to go where the server stores none; `light` is then as it was.
pub fn light_raw(table: &LightTable, request: Request) -> Option<()> {
    let Request {
        kind,
        sections,
        air,
        states,
        words,
        ..
    } = request;
    let layers = sections + 2;
    if request.blocks.len() != 9 * sections * BLOCK_INTS
        || request.light.len() != 9 * layers
        || request.nibbles.len() != 9 * layers * NIBBLES
        || air as usize >= table.len()
        || states.iter().any(|s| *s as usize >= table.len())
    {
        return None;
    }
    let mut blocks: [Option<Blocks>; 9] = Default::default();
    for (chunk, info) in blocks
        .iter_mut()
        .zip(request.blocks.chunks_exact(sections * BLOCK_INTS))
    {
        if info[3] < 0 {
            continue;
        }
        let mut list = Vec::with_capacity(sections);
        for s in info.as_chunks::<BLOCK_INTS>().0 {
            list.push(if s[3] == 0 {
                let state = u16::try_from(s[0]).ok()?;
                ((state as usize) < table.len()).then_some(Section::Uniform(state))?
            } else {
                let (at, len) = (usize::try_from(s[0]).ok()?, usize::try_from(s[1]).ok()?);
                let (from, bits) = (usize::try_from(s[2]).ok()?, u32::try_from(s[3]).ok()?);
                let palette = states.get(at..at.checked_add(len)?)?;
                // Without a palette a cell could name any state the bits can hold.
                if len == 0 && (1_usize << bits.min(16)) > table.len().next_power_of_two() {
                    return None;
                }
                let count = CELLS.div_ceil(64_u32.checked_div(bits)? as usize);
                let words = words.get(from..from.checked_add(count)?)?;
                Section::Packed(Packed::new(palette, words, bits)?)
            });
        }
        *chunk = Some(Blocks {
            sections: list,
            air,
        });
    }
    blocks[4].as_ref()?;

    let absent = LightSection::Absent(if kind == Kind::Sky { 15 } else { 0 });
    // The neighbours read their light from a copy of nothing: the shared borrow ends before the
    // changed sections are written back.
    let stored: &[u8] = request.nibbles;
    let mut lit: [Option<Layer>; 9] = Default::default();
    for (c, layer) in lit.iter_mut().enumerate() {
        let codes = &request.light[c * layers..(c + 1) * layers];
        if codes[0] == light::UNLIT || blocks[c].is_none() {
            continue;
        }
        let mut list = Vec::with_capacity(layers);
        for (s, code) in codes.iter().enumerate() {
            let at = (c * layers + s) * NIBBLES;
            list.push(match *code {
                light::ABSENT => absent.clone(),
                light::DARK => LightSection::Uniform(0),
                light::DATA => LightSection::Nibbles(stored[at..at + NIBBLES].try_into().ok()?),
                _ => return None,
            });
        }
        *layer = Some(Layer { sections: list });
    }
    let mut middle = lit[4].take()?;
    let done = QUEUE.with_borrow_mut(|queue| {
        light_into(
            kind,
            table,
            blocks.each_ref().map(Option::as_ref),
            lit.each_mut().map(Option::as_mut),
            &mut middle,
            queue,
        )
    });
    if !done {
        return None;
    }
    lit[4] = Some(middle);
    // Take what changed out of the layers, which still borrow the buffer it goes into.
    let mut changed: Vec<(usize, Option<Box<[u8; CELLS]>>)> = Vec::new();
    for (c, layer) in lit.into_iter().enumerate() {
        for (s, section) in layer.into_iter().flat_map(|l| l.sections).enumerate() {
            match section {
                LightSection::Cells(cells) => changed.push((c * layers + s, Some(cells))),
                LightSection::Uniform(15) => changed.push((c * layers + s, None)),
                _ => {}
            }
        }
    }
    for (at, cells) in changed {
        request.light[at] = if let Some(cells) = cells {
            let out = &mut request.nibbles[at * NIBBLES..(at + 1) * NIBBLES];
            for (byte, pair) in out.iter_mut().zip(cells.as_chunks::<2>().0) {
                *byte = pair[0] | pair[1] << 4;
            }
            light::CHANGED
        } else {
            light::FULL
        };
    }
    Some(())
}

// Vanilla's direction order, which the caller's face masks follow too.
const _: () = assert!(STEP.len() == 6);
