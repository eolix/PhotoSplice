//! A budget for the template values a TySh rebuild copies into its output runs: every rebuilt
//! style run and paragraph keeps the keys its template run holds that the model does not, so one
//! large kept value restyled into many runs (a 1 MB value times 10 000 runs) would have no limit.

use crate::engine_data::Value as E;

/// Cumulative node and string-byte budgets for the template values copied into one rebuild's runs.
const MAX_COPIED_NODES: usize = 1 << 22;
const MAX_COPIED_BYTES: usize = 64 << 20;

/// Values at most this large survive [`compact`]: far above any style value Reference writes.
const SMALL_NODES: usize = 256;
const SMALL_BYTES: usize = 4096;

/// Whether every value `copies` yields fits [`MAX_COPIED_NODES`] and [`MAX_COPIED_BYTES`] taken
/// together (stops at the first one over).
fn all_copies_fit<'a>(copies: impl IntoIterator<Item = &'a E>) -> bool {
    let (mut nodes, mut bytes) = (MAX_COPIED_NODES, MAX_COPIED_BYTES);
    copies.into_iter().all(|v| fits_budget(v, &mut nodes, &mut bytes))
}

/// `v` without its oversized values: along `path` each dictionary keeps its small entries and
/// the next step of the path, so every ordinary key is still copied and only data no real file
/// holds at that size is left out. `None` when `v` is not a dictionary.
fn compact(v: &E, path: &[&str]) -> Option<E> {
    let E::Dict(items) = v else { return None };
    let small = |k: &str, x: &E| k.len() <= SMALL_BYTES && fits_budget(x, &mut { SMALL_NODES }, &mut { SMALL_BYTES });
    let kept = items.iter().filter_map(|(k, x)| match path.split_first() {
        Some((head, rest)) if k == head => compact(x, rest).map(|c| (k.clone(), c)),
        _ => small(k, x).then(|| (k.clone(), x.clone())),
    });
    Some(E::Dict(kept.collect()))
}

/// Whether `v` fits within the remaining `(nodes, bytes)` budget, deducting its nodes and string
/// bytes as it walks (stops at the first value over).
fn fits_budget(v: &E, nodes: &mut usize, bytes: &mut usize) -> bool {
    let Some(left) = nodes.checked_sub(1) else { return false };
    *nodes = left;
    match v {
        E::Dict(items) => items.iter().all(|(k, x)| {
            let Some(rem) = bytes.checked_sub(k.len()) else { return false };
            *bytes = rem;
            fits_budget(x, nodes, bytes)
        }),
        E::Array(items) => items.iter().all(|x| fits_budget(x, nodes, bytes)),
        E::String(s) | E::Name(s) => {
            let Some(rem) = bytes.checked_sub(s.len()) else { return false };
            *bytes = rem;
            true
        }
        E::Bytes(b) => {
            let Some(rem) = bytes.checked_sub(b.len()) else { return false };
            *bytes = rem;
            true
        }
        _ => true,
    }
}

/// The template runs `uses` copies (by index, one copy per output run), as many as fit the copy
/// budget: whole, else with their oversized values compacted out (keeping the dictionaries along
/// `path`), else none (the output runs then hold the model's keys alone).
pub(super) fn affordable(values: &[&E], path: &[&str], uses: impl Iterator<Item = Option<usize>> + Clone) -> Vec<Option<E>> {
    let fit = |vs: &[Option<E>]| all_copies_fit(uses.clone().flatten().filter_map(|i| vs.get(i).and_then(Option::as_ref)));
    let whole: Vec<Option<E>> = values.iter().map(|v| Some((*v).clone())).collect();
    if fit(&whole) {
        return whole;
    }
    let small: Vec<Option<E>> = values.iter().map(|v| compact(v, path)).collect();
    if fit(&small) {
        return small;
    }
    vec![None; values.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_keeps_small_keys_along_the_path_and_drops_huge_ones() {
        let sheet = E::Dict(vec![("NoBreak".into(), E::Bool(true)), ("Huge".into(), E::String("y".repeat(SMALL_BYTES + 1)))]);
        let run = E::Dict(vec![("StyleSheet".into(), E::Dict(vec![("StyleSheetData".into(), sheet)])), ("Big".into(), E::String("z".repeat(SMALL_BYTES + 1)))]);
        let c = compact(&run, &["StyleSheet", "StyleSheetData"]).unwrap();
        let data = c.path(&["StyleSheet", "StyleSheetData"]).unwrap();
        assert_eq!(data.get("NoBreak"), Some(&E::Bool(true)));
        assert!(data.get("Huge").is_none() && c.get("Big").is_none());
        assert!(compact(&E::Int(1), &[]).is_none());
    }

    #[test]
    fn affordable_falls_back_to_compact_then_none() {
        let small = E::Dict(vec![("a".into(), E::Int(1))]);
        assert_eq!(affordable(&[&small], &[], std::iter::repeat_n(Some(0), 1000)), vec![Some(small.clone())]);
        let huge = E::Dict(vec![("a".into(), E::Int(1)), ("h".into(), E::String("y".repeat(1 << 20)))]);
        assert_eq!(affordable(&[&huge], &[], std::iter::repeat_n(Some(0), 100)), vec![Some(small.clone())], "compacted");
        // Even an empty compacted dictionary is a node: more copies than the node budget get none.
        let wide = E::Dict(vec![("m".into(), E::Array(vec![E::Int(0); SMALL_NODES]))]);
        assert_eq!(affordable(&[&wide], &[], std::iter::repeat_n(Some(0), MAX_COPIED_NODES + 1)), vec![None]);
    }
}
