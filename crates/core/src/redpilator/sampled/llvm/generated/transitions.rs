//! Compile token departures/arrivals into bounded routing and piston notification plans.
use super::{COMPONENT_BYTES, TaskMonitor};
use std::collections::{BTreeSet, HashMap};

const NONE: u32 = u32::MAX;
const CONDITIONAL: u32 = NONE - 1;
const MAX_WORDS: usize = 16 * 1024 * 1024;
const MAX_STATES: usize = 16;
const INDEX_MASK: usize = 0xff_ffff;

fn word(data: &[u8], index: usize) -> u32 {
    u32::from_le_bytes(data[index * 4..][..4].try_into().unwrap())
}

fn range(data: &[u8], start: u32, count: u32) -> &[u8] {
    &data[start as usize * 4..][..count as usize * 4]
}

fn check_cancelled(monitor: Option<&TaskMonitor>) -> Result<(), String> {
    if monitor.is_some_and(TaskMonitor::cancelled) {
        Err("LLVM compilation cancelled".into())
    } else {
        Ok(())
    }
}

/// When no two tokens can reach the same cell, one record resolves both directions of the lookup.
pub(super) fn unique_cell_locations<'a>(section: impl Fn(usize) -> &'a [u8]) -> Vec<u32> {
    let cells = section(16);
    let count = cells.len() / 28;
    if section(13).is_empty() || count > MAX_WORDS / 8 || cells.chunks_exact(28).any(|cell| word(cell, 2) > 1) {
        return Vec::new();
    }
    let mut locations = Vec::with_capacity(2 * count);
    for (id, cell) in cells.chunks_exact(28).enumerate() {
        let shapes = section(53);
        let inert = word(shapes, 2 * id + 1) == 0 && (word(shapes, 2 * id) != NONE || word(cell, 6) == 0);
        locations.extend([NONE, u32::from(inert) << 31]);
    }
    for (token, positions) in section(12).chunks_exact(8).enumerate() {
        let ids = range(section(13), word(positions, 0), word(positions, 1));
        for (local, id) in ids.chunks_exact(4).enumerate() {
            let cell = word(id, 0) as usize;
            if locations[2 * cell] != NONE || word(cells, cell * 7 + 2) != 1 || word(section(17), word(cells, cell * 7 + 1) as usize) != token as u32
            {
                return Vec::new();
            }
            locations[2 * cell] = token as u32;
            locations[2 * cell + 1] |= local as u32;
        }
    }
    if cells
        .chunks_exact(28)
        .enumerate()
        .any(|(i, cell)| word(cell, 2) == 1 && locations[2 * i] == NONE)
    {
        return Vec::new();
    }
    locations
}

#[derive(Default)]
pub(super) struct RouteDeltas {
    pub(super) sites: Vec<u32>,   // cost and changes, or CONDITIONAL and first state row
    pub(super) tokens: Vec<u32>,  // axis start/count for conditional sites
    pub(super) axes: Vec<u32>,    // token and mixed-radix stride
    pub(super) plans: Vec<u32>,   // work, packed change count/offset
    pub(super) changes: Vec<u32>, // attenuation/link index, precomputed input update or NONE
}

// Immutable token sources can update an ordinary piston or an unwatched deferred wire directly.
fn fixed_inputs<'a>(section: impl Fn(usize) -> &'a [u8], components: &[u8]) -> Vec<u32> {
    let mut watched = vec![false; components.len() / COMPONENT_BYTES];
    for row in section(3).chunks_exact(12) {
        watched[word(row, 0) as usize] = true;
    }
    let sources = section(11);
    section(25)
        .chunks_exact(32)
        .map(|row| {
            let target = word(row, 0) as usize;
            let source = word(row, 3);
            if source >> 31 == 0 || word(row, 1) != 0 || target > INDEX_MASK {
                return NONE;
            }
            let kind = components[target * COMPONENT_BYTES + 12];
            let strength = word(sources, (source & 0x7fff_ffff) as usize * 3 + 1);
            if (kind == 8 || (kind == 5 && !watched[target])) && (strength == 0 || strength == 15) {
                target as u32 | u32::from(strength == 15) << 28 | u32::from(kind == 5) << 29
            } else {
                NONE
            }
        })
        .collect()
}

struct Reader<'a> {
    axes: &'a [u32],
    costs: &'a [u32],
    levels: &'a [u32],
    links: &'a [u8],
    token_stride: usize,
    absent: usize,
}

impl Reader<'_> {
    fn level(&self, state: usize, link: usize) -> u8 {
        let byte = state * (self.links.len() / 4) + link;
        (self.levels[byte / 4] >> (8 * (byte % 4))) as u8
    }

    fn append_changes(&self, cell: usize, changes: &mut Vec<[u32; 2]>) -> Option<[u64; 2]> {
        let placed = self.absent + (cell + 1) * self.token_stride;
        let absent_cost = self.costs[self.absent];
        let placed_cost = self.costs[placed];
        if absent_cost == NONE || placed_cost == NONE {
            return None;
        }
        let mut link_work = 0;
        for i in 0..self.links.len() / 4 {
            let absent = self.level(self.absent, i);
            let present = self.level(placed, i);
            if absent != present {
                if changes.len() == 255 {
                    return None;
                }
                link_work += u64::from(absent != 255) + u64::from(present != 255);
                let link = word(self.links, i);
                changes.push([link | u32::from(absent) << 24, link | u32::from(present) << 24]);
            }
        }
        Some([u64::from(absent_cost) + link_work, u64::from(placed_cost) + link_work])
    }
}

pub(super) fn route_deltas<'a>(
    section: impl Fn(usize) -> &'a [u8] + Copy,
    cache: &[u32],
    components: &[u8],
    monitor: Option<&TaskMonitor>,
) -> Result<RouteDeltas, String> {
    let tokens = section(12);
    let link_count = section(25).len() / 32;
    let site_words = section(13).len(); // four u32s per cell (two rows of two words)
    if cache.is_empty() || link_count > INDEX_MASK + 1 || site_words.saturating_add(tokens.len() / 4) > MAX_WORDS {
        return Ok(RouteDeltas::default());
    }
    let links = section(39);
    let mut owned = vec![false; link_count];
    for i in 0..links.len() / 4 {
        // The old attenuation is derivable only when one reader owns the link.
        if std::mem::replace(&mut owned[word(links, i) as usize], true) {
            return Ok(RouteDeltas::default());
        }
    }
    let fixed = fixed_inputs(section, components);
    let mut out = RouteDeltas {
        sites: [NONE, 0].repeat(site_words / 2),
        tokens: vec![0; tokens.len() / 4],
        ..Default::default()
    };
    let mut digits = vec![0; tokens.len() / 8];
    let mut readers = Vec::new();
    let mut changes = Vec::new();
    let mut pending = Vec::new();
    let mut interned = HashMap::<Vec<u32>, u32>::new();
    let mut sequence = Vec::new();
    let mut any_plan = false;
    let mut comparisons_left = 64 * 1024 * 1024usize;
    'token: for (token, by_token) in section(40).chunks_exact(8).enumerate() {
        check_cancelled(monitor)?;
        let count = word(by_token, 1);
        let cells = word(tokens, token * 2 + 1) as usize;
        let first = word(section(18), token * 2) as usize * 4;
        if count == 0 {
            out.sites[first..first + 4 * cells].fill(0);
            continue;
        }
        readers.clear();
        let mut other_tokens = BTreeSet::new();
        let mut comparisons = 0usize;
        for id in range(section(41), word(by_token, 0), count).chunks_exact(4) {
            let id = word(id, 0) as usize;
            let record = &cache[4 * id..];
            if record[2] == NONE {
                continue 'token;
            }
            let axes = &cache[record[0] as usize..][..record[1] as usize * 2];
            let mut token_stride = 0;
            for axis in axes.chunks_exact(2) {
                if axis[0] as usize == token {
                    token_stride = axis[1] as usize;
                } else {
                    other_tokens.insert(axis[0] as usize);
                }
            }
            if token_stride == 0 {
                continue 'token;
            }
            let link_count = word(section(38), id * 3 + 2);
            comparisons = comparisons.saturating_add(1 + link_count as usize);
            readers.push(Reader {
                axes,
                costs: &cache[record[2] as usize..],
                levels: &cache[record[3] as usize..],
                links: range(links, word(section(38), id * 3 + 1), link_count),
                token_stride,
                absent: 0,
            });
        }
        let mut states = 1usize;
        let mut axes = Vec::new();
        for other in other_tokens {
            let radix = word(tokens, other * 2 + 1) as usize + 1;
            if radix > MAX_STATES / states {
                continue 'token;
            }
            axes.push((other, radix, states));
            states *= radix;
        }
        let pairs = cells.saturating_mul(states);
        let comparisons = comparisons.saturating_mul(pairs);
        let used = out.sites.len() + out.tokens.len() + out.axes.len() + out.plans.len() + out.changes.len();
        let needed = pairs.saturating_mul(4).saturating_add(axes.len() * 2);
        if needed > MAX_WORDS - used || comparisons > comparisons_left {
            continue;
        }
        comparisons_left -= comparisons;
        pending.clear();
        pending.resize(2 * pairs, [NONE, 0]);
        interned.clear();
        let max_changes = out.changes.len() + MAX_WORDS - used - needed;
        for state in 0..states {
            for &(id, radix, stride) in &axes {
                digits[id] = state / stride % radix;
            }
            digits[token] = 0;
            for r in &mut readers {
                r.absent = r.axes.chunks_exact(2).map(|a| digits[a[0] as usize] * a[1] as usize).sum();
            }
            'cell: for cell in 0..cells {
                let mut costs = [0u64; 2];
                changes.clear();
                for reader in &readers {
                    let Some([departure, arrival]) = reader.append_changes(cell, &mut changes) else {
                        continue 'cell;
                    };
                    costs[0] += departure;
                    costs[1] += arrival;
                }
                if costs.iter().any(|&v| v >= u64::from(CONDITIONAL)) {
                    continue;
                }
                for (direction, cost) in costs.into_iter().enumerate() {
                    sequence.clear();
                    sequence.extend(changes.iter().map(|pair| pair[direction]));
                    let packed = if sequence.is_empty() {
                        0
                    } else if let Some(&known) = interned.get(&sequence) {
                        known
                    } else {
                        if out.changes.len() + 2 * sequence.len() > max_changes {
                            continue;
                        }
                        let packed = (sequence.len() as u32) << 24 | (out.changes.len() / 2) as u32;
                        for &change in &sequence {
                            let tag = fixed[(change as usize) & INDEX_MASK];
                            let strength = if tag & (1 << 28) != 0 { 15u32 } else { 0 };
                            out.changes.extend([change, tag | strength.saturating_sub(change >> 24) << 24]);
                        }
                        interned.insert(sequence.clone(), packed);
                        packed
                    };
                    pending[(2 * cell + direction) * states + state] = [cost as u32, packed];
                    any_plan = true;
                }
            }
        }
        let mut conditional = false;
        for (site, rows) in pending.chunks_exact(states).enumerate() {
            // Equal work and interned change lists prove independence from all other token digits.
            let plan = if rows.iter().all(|r| r == &rows[0]) {
                rows[0]
            } else {
                conditional = true;
                let offset = (out.plans.len() / 2) as u32;
                out.plans.extend_from_slice(rows.as_flattened());
                [CONDITIONAL, offset]
            };
            out.sites[first + 2 * site..][..2].copy_from_slice(&plan);
        }
        if conditional {
            out.tokens[token * 2..][..2].copy_from_slice(&[(out.axes.len() / 2) as u32, axes.len() as u32]);
            out.axes.extend(axes.iter().flat_map(|&(id, _, stride)| [id as u32, stride as u32]));
        }
    }
    if !any_plan {
        return Ok(RouteDeltas::default());
    }
    Ok(out)
}

// An empty switched list has no wire changes. With switched recipients, only unconditional
// piston callbacks can be collapsed, and only if every other row is provably inert.
fn piston_callbacks(steps: &[u8], components: &[u8], watched: &[bool], actions: &mut Vec<[u32; 2]>) -> Option<bool> {
    let mut needs_empty = false;
    let mut previous = 0;
    actions.clear();
    for (i, step) in steps.chunks_exact(20).enumerate() {
        let target = word(step, 0);
        let node = (target & 0x7fff_ffff) as usize;
        let kind = components[node * COMPONENT_BYTES + 12];
        if word(step, 2) != 0 {
            needs_empty |= watched[node];
        } else if word(step, 1) != 0 {
            if kind != 8 || actions.len() == 4 {
                return None;
            }
            actions.push([target, (i + 1 - previous) as u32]);
            previous = i + 1;
        } else {
            needs_empty |= target >> 31 == 0 && kind != 8 && (kind != 5 || watched[node]);
        }
    }
    Some(needs_empty)
}

pub(super) fn piston_notifications<'a>(
    section: impl Fn(usize) -> &'a [u8],
    direct: &[u32],
    components: &[u8],
    monitor: Option<&TaskMonitor>,
) -> Result<[Vec<u32>; 2], String> {
    let entries = direct.len() / 16 * 4;
    if entries == 0 || entries > MAX_WORDS {
        return Ok(Default::default());
    }
    let mut plans = [NONE, 0].repeat(entries / 2);
    let mut actions = Vec::new();
    let mut interned = HashMap::<Vec<[u32; 2]>, u32>::new();
    let mut callbacks = Vec::new();
    let mut watched = vec![false; components.len() / COMPONENT_BYTES];
    for row in section(3).chunks_exact(12) {
        watched[word(row, 0) as usize] = true;
    }
    for (token, cells) in section(12).chunks_exact(8).enumerate() {
        check_cancelled(monitor)?;
        for local in 0..word(cells, 1) as usize {
            let cell = word(section(13), word(cells, 0) as usize + local) as usize;
            if word(section(53), 2 * cell + 1) != 0 || (word(section(53), 2 * cell) == NONE && word(section(16), 7 * cell + 6) != 0) {
                continue;
            }
            let index = word(section(18), 2 * token) as usize + local;
            let row = &direct[16 * index..];
            for direction in 0..2 {
                let start = row[2 + direction * 2] as usize;
                let count = row[3 + direction * 2];
                if count > 255 {
                    continue;
                }
                let steps = &section(23)[start * 20..][..count as usize * 20];
                let Some(needs_empty) = piston_callbacks(steps, components, &watched, &mut callbacks) else {
                    continue;
                };
                let offset = if let Some(&known) = interned.get(&callbacks) {
                    known
                } else {
                    if actions.len() + callbacks.len() * 2 > MAX_WORDS - plans.len() {
                        continue;
                    }
                    let offset = (actions.len() / 2) as u32;
                    actions.extend_from_slice(callbacks.as_flattened());
                    interned.insert(callbacks.clone(), offset);
                    offset
                };
                let flat = row[14] != NONE && row[6 + direction * 2] != NONE && row[11 + direction * 2] == 0;
                let flags = count | (callbacks.len() as u32) << 8 | u32::from(needs_empty) << 16 | u32::from(flat) << 17;
                plans[(index * 2 + direction) * 2..][..2].copy_from_slice(&[offset, flags]);
            }
        }
    }
    if interned.is_empty() {
        return Ok(Default::default());
    }
    Ok([plans, actions])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::redpilator::sampled::llvm::generated::bytes;

    #[test]
    fn unique_cells_preserve_local_order_and_reject_shared_or_missing_owners() {
        let mut sections = vec![Vec::new(); 54];
        sections[12] = bytes(&[0, 2]);
        sections[13] = bytes(&[1, 0]);
        sections[16] = bytes(&[0, 0, 1, 0, 0, 0, 0, 0, 1, 1, 0, 0, 0, 1]);
        sections[17] = bytes(&[0, 0]);
        sections[53] = bytes(&[0, 0, NONE, 0]);
        assert_eq!(unique_cell_locations(|i| &sections[i]), [0, (1 << 31) | 1, 0, 0]);
        sections[12] = bytes(&[0, 1]);
        assert!(unique_cell_locations(|i| &sections[i]).is_empty());
        sections[16][8..12].copy_from_slice(&2u32.to_le_bytes());
        assert!(unique_cell_locations(|i| &sections[i]).is_empty());
    }

    #[test]
    fn deltas_preserve_reader_order_direction_cost_and_invalid_states() {
        let mut sections = vec![Vec::new(); 42];
        sections[12] = bytes(&[0, 1, 1, 1]);
        sections[13] = bytes(&[0, 1]);
        sections[18] = bytes(&[0, 1, 1, 1]);
        sections[25] = bytes(&[0; 8 * 8]);
        sections[38] = bytes(&[0, 0, 1, 1, 1, 1]);
        sections[39] = bytes(&[7, 3]);
        sections[40] = bytes(&[0, 2, 2, 1]);
        sections[41] = bytes(&[0, 1, 0]);
        let cache = [
            8, 2, 14, 20, 12, 1, 18, 21, // reader descriptors
            0, 1, 1, 2, 0, 1, // axes and strides
            1, 3, 7, NONE, 2, 4, // costs
            0x040201ff, 0x0402, // attenuations
        ];
        let deltas = route_deltas(|i| &sections[i], &cache, &[], None).unwrap();
        assert_eq!(&deltas.tokens[..2], &[0, 1]);
        assert_eq!(&deltas.sites[..4], &[CONDITIONAL, 0, CONDITIONAL, 2]);
        assert_eq!(&deltas.axes[..2], &[1, 1]);
        assert_eq!(&deltas.plans[..8], &[6, 2 << 24, NONE, 0, 10, (2 << 24) | 2, NONE, 0]);
        assert_eq!(
            &deltas.changes[..8],
            &[0xff000007, NONE, 0x02000003, NONE, 0x01000007, NONE, 0x04000003, NONE]
        );
        let mut invariant = cache;
        invariant[16..18].copy_from_slice(&[1, 3]);
        invariant[20] = 0x01ff01ff;
        let fixed = route_deltas(|i| &sections[i], &invariant, &[], None).unwrap();
        assert_eq!(&fixed.sites[..4], &[6, 2 << 24, 10, (2 << 24) | 2]);
        sections[39] = bytes(&[7, 7]);
        assert!(route_deltas(|i| &sections[i], &cache, &[], None).unwrap().tokens.is_empty());
    }

    #[test]
    fn notification_gaps_preserve_head_order_and_require_empty_for_watched_wires() {
        let mut components = [0; 2 * COMPONENT_BYTES];
        components[12] = 8;
        components[COMPONENT_BYTES + 12] = 5;
        let rows = bytes(&[1, 0, 1, 0, 0, 0x80000000, 1, 0, 0, 0, 0, 0, 0, 0, 1, 0, 1, 0, 0, 0]);
        let mut actions = Vec::new();
        assert_eq!(piston_callbacks(&rows, &components, &[false, true], &mut actions), Some(true));
        assert_eq!(actions, [[0x80000000, 2], [0, 2]]);
        assert_eq!(piston_callbacks(&rows, &components, &[false, false], &mut actions), Some(false));
        assert_eq!(piston_callbacks(&bytes(&[1, 1, 0, 0, 0]), &components, &[false; 2], &mut actions), None);
    }

    #[test]
    fn notification_plans_keep_shape_steps_and_fallback_observers_on_the_canonical_path() {
        let mut sections = vec![Vec::new(); 54];
        sections[12] = bytes(&[0, 3]);
        sections[13] = bytes(&[0, 1, 2]);
        let mut cells = [0; 21];
        cells[13] = 1;
        sections[16] = bytes(&cells);
        sections[18] = bytes(&[0, 3]);
        sections[53] = bytes(&[0, 1, NONE, 0, 0, 0]);
        let [plans, actions] = piston_notifications(|i| &sections[i], &[0; 48], &[], None).unwrap();
        assert_eq!(plans, [NONE, 0, NONE, 0, NONE, 0, NONE, 0, 0, 1 << 17, 0, 1 << 17]);
        assert!(actions.is_empty());
    }
}
