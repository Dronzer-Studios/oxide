//! What each block state does to light, read from `reference/light_facts.tsv`.

use ahash::AHashMap;
use anyhow::{bail, Context, Result};

/// Index into [`LightTable::masks`] of a face that stops nothing.
const EMPTY: u16 = 0;
/// Index of a face that stops everything.
const FULL: u16 = 1;

/// One block state's effect on light.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Props {
    pub emission: u8,
    /// Vanilla's `lightDampening`, 0 to 15. A step costs at least 1 whatever this says.
    pub dampening: u8,
    /// Whether [`Self::faces`] matters (`canOcclude && useShapeForLightOcclusion`).
    pub shaped: bool,
    /// Mask per face, in vanilla's `Direction` order: down, up, north, south, west, east.
    pub faces: [u16; 6],
}

/// Light properties by state id. Ids are the caller's own: it registers the states it uses.
#[derive(Clone, Debug)]
pub struct LightTable {
    props: Vec<Props>,
    masks: Vec<[u64; 4]>,
}

impl LightTable {
    /// A table over hand-made properties. Masks 0 and 1 must be the empty and the full face.
    #[must_use]
    pub fn new(props: Vec<Props>, masks: Vec<[u64; 4]>) -> Self {
        assert!(masks.len() >= 2 && masks[0] == [0; 4] && masks[1] == [u64::MAX; 4]);
        Self { props, masks }
    }

    #[inline]
    #[must_use]
    pub fn get(&self, state: u16) -> &Props {
        &self.props[state as usize]
    }

    /// Whether light is stopped between two touching faces (vanilla `faceShapeOccludes`): it is
    /// when they cover the whole face between them.
    #[inline]
    #[must_use]
    pub fn occludes(&self, from: u16, to: u16) -> bool {
        if from == FULL || to == FULL {
            return true;
        }
        if from == EMPTY || to == EMPTY {
            return false;
        }
        let (a, b) = (&self.masks[from as usize], &self.masks[to as usize]);
        a.iter().zip(b).all(|(a, b)| a | b == u64::MAX)
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.props.is_empty()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.props.len()
    }
}

/// `light_facts.tsv`: the table for every state of the game, and the id of each state's name.
///
/// # Errors
/// If a line is not in the format `scripts/LightFactsExporter.java` writes.
pub fn parse_facts(text: &str) -> Result<(LightTable, AHashMap<String, u16>)> {
    let (mut props, mut masks, mut ids) = (Vec::new(), Vec::new(), AHashMap::new());
    for (n, line) in text.lines().enumerate() {
        let context = || format!("light facts line {}", n + 1);
        let cols: Vec<&str> = line.split('\t').collect();
        if let ["mask", id, hex] = cols[..] {
            if id.parse::<usize>().with_context(context)? != masks.len() || hex.len() != 64 {
                bail!("{}: bad mask", context());
            }
            let mut mask = [0u64; 4];
            for (i, word) in mask.iter_mut().enumerate() {
                *word = u64::from_str_radix(&hex[i * 16..i * 16 + 16], 16).with_context(context)?;
            }
            masks.push(mask);
        } else if let [state, emission, dampening, faces] = cols[..] {
            let mut p = Props {
                emission: emission.parse().with_context(context)?,
                dampening: dampening.parse().with_context(context)?,
                ..Props::default()
            };
            if faces != "-" {
                p.shaped = true;
                let list: Vec<u16> = faces
                    .split(' ')
                    .map(str::parse)
                    .collect::<Result<_, _>>()
                    .with_context(context)?;
                p.faces = list.try_into().ok().with_context(context)?;
                if p.faces.iter().any(|&f| f as usize >= masks.len()) {
                    bail!("{}: unknown mask", context());
                }
            }
            let id = u16::try_from(props.len()).with_context(context)?;
            ids.insert(state.to_owned(), id);
            props.push(p);
        } else {
            bail!("{}: unexpected columns", context());
        }
    }
    if masks.len() < 2 || masks[0] != [0; 4] || masks[1] != [u64::MAX; 4] {
        bail!("light facts must begin with the empty and the full mask");
    }
    Ok((LightTable { props, masks }, ids))
}
