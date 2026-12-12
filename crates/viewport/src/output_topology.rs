// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::{HashMap, HashSet};
use viewport_ipc::event::VrrMode;

pub fn vrr_effective(mode: VrrMode, fullscreen: bool, game_or_video: bool) -> bool {
    match mode {
        VrrMode::Off => false,
        VrrMode::Always => true,
        VrrMode::Fullscreen => fullscreen,
        VrrMode::GameOrVideo => game_or_video,
    }
}

/// Validate direct physical-head mirroring. Sources must be real, independent
/// heads on the same GPU; disallowing source-as-sink also disallows chains and
/// cycles without needing renderer recursion.
///
/// The GPU answer for a head must also be known: `None == None` is not
/// "same GPU", it is "no answer twice" — a backend that cannot name a
/// device (or a head it no longer has) must not bless a pair it never
/// compared. `output_gpu` maps every headless name to GPU 0, so in a
/// mixed session a virtual head mirrors a GPU-0 DRM head (same renderer
/// family, direct scanout of the virtual buffer) while a GPU ≥ 1 DRM
/// head refuses it as cross-GPU; `None` only ever means the head is not
/// on a backend that was asked, which `validate` refuses.
pub fn validate(
    mirrors: &HashMap<String, String>,
    present: &HashSet<String>,
    gpu: impl Fn(&str) -> Option<usize>,
) -> Result<(), String> {
    for (sink, source) in mirrors {
        if sink == source {
            return Err(format!("{sink} cannot mirror itself"));
        }
        // `Some("")` in the request/config layer spells "not mirrored"
        // (`config_apply`'s stale-mirror sweep and the save round-trip
        // both lean on it). An empty source reaching this map is
        // therefore a detach, not a head that fails to exist — and it
        // must not poison validation of the pairs around it. The
        // self-check above still runs first: two empty names are a
        // nameless head paired with itself, not a detach.
        if source.is_empty() {
            continue;
        }
        if !present.contains(sink) {
            return Err(format!("mirror sink {sink} does not exist"));
        }
        if !present.contains(source) {
            return Err(format!("mirror source {source} does not exist"));
        }
        if mirrors.contains_key(source) {
            return Err(format!("mirror chain {sink} -> {source} is not supported"));
        }
        let (sink_gpu, source_gpu) = (gpu(sink), gpu(source));
        if sink_gpu != source_gpu {
            return Err(format!("{sink} and {source} are on different GPUs"));
        }
        if sink_gpu.is_none() {
            return Err(format!("cannot tell which GPU {sink} and {source} are on"));
        }
    }
    Ok(())
}

/// Remove a physical head deterministically. If it was a source, the
/// lexicographically first surviving sink becomes the desktop and remaining
/// sinks mirror it. One logical desktop therefore survives a source unplug.
pub fn remove(
    mirrors: &mut HashMap<String, String>,
    gone: &str,
    enabled: &HashSet<String>,
) -> Option<String> {
    mirrors.remove(gone);
    let sinks: Vec<String> = mirrors
        .iter()
        .filter(|(_, source)| source.as_str() == gone)
        .map(|(sink, _)| sink.clone())
        .collect();
    let promoted = sinks
        .iter()
        .filter(|sink| enabled.contains(*sink))
        .min()
        .cloned();
    for sink in sinks {
        if Some(&sink) == promoted.as_ref() {
            mirrors.remove(&sink);
        } else if let Some(source) = promoted.as_ref() {
            mirrors.insert(sink, source.clone());
        } else {
            mirrors.remove(&sink);
        }
    }
    promoted
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names() -> HashSet<String> {
        ["A", "B", "C", "D"]
            .into_iter()
            .map(str::to_owned)
            .collect()
    }

    fn same_gpu(_name: &str) -> Option<usize> {
        Some(0)
    }

    /// Two GPUs: `A`–`C` on the first, `D` beyond it, so a mirror that
    /// must not cross a card has somewhere to cross to.
    fn two_gpus(name: &str) -> Option<usize> {
        Some(usize::from(name == "D"))
    }

    #[test]
    fn rejects_a_self_mirror() {
        let map = HashMap::from([("A".into(), "A".into())]);
        assert!(validate(&map, &names(), same_gpu)
            .unwrap_err()
            .contains("itself"));
    }

    #[test]
    fn rejects_a_missing_sink_and_a_missing_source() {
        let map = HashMap::from([("gone".into(), "A".into())]);
        assert!(validate(&map, &names(), same_gpu)
            .unwrap_err()
            .contains("mirror sink gone does not exist"));
        let map = HashMap::from([("A".into(), "gone".into())]);
        assert!(validate(&map, &names(), same_gpu)
            .unwrap_err()
            .contains("mirror source gone does not exist"));
    }

    #[test]
    fn rejects_a_chain() {
        let map = HashMap::from([("A".into(), "B".into()), ("B".into(), "C".into())]);
        assert!(validate(&map, &names(), same_gpu)
            .unwrap_err()
            .contains("chain"));
    }

    #[test]
    fn rejects_a_two_cycle_and_a_three_cycle() {
        let map = HashMap::from([("A".into(), "B".into()), ("B".into(), "A".into())]);
        assert!(validate(&map, &names(), same_gpu)
            .unwrap_err()
            .contains("chain"));
        let map = HashMap::from([
            ("A".into(), "B".into()),
            ("B".into(), "C".into()),
            ("C".into(), "A".into()),
        ]);
        assert!(validate(&map, &names(), same_gpu)
            .unwrap_err()
            .contains("chain"));
    }

    #[test]
    fn rejects_a_cross_gpu_pair_and_accepts_a_same_gpu_one() {
        let map = HashMap::from([("A".into(), "D".into())]);
        assert!(validate(&map, &names(), two_gpus)
            .unwrap_err()
            .contains("different GPUs"));
        let map = HashMap::from([("B".into(), "C".into())]);
        assert!(validate(&map, &names(), two_gpus).is_ok());
    }

    #[test]
    fn rejects_a_pair_whose_gpus_cannot_be_told() {
        // `None == None` used to read as "same GPU": a backend that cannot
        // name a device for either head must not bless the pair. Neither
        // "I know one head and not the other" nor "I know neither" counts.
        let map = HashMap::from([("A".into(), "B".into())]);
        let err = validate(&map, &names(), |_| None).unwrap_err();
        assert!(err.contains("cannot tell which GPU"), "{err}");
        let err = validate(&map, &names(), |name| (name == "A").then_some(0)).unwrap_err();
        assert!(err.contains("different GPUs"), "{err}");
    }

    #[test]
    fn a_self_mirror_is_rejected_before_any_gpu_check() {
        // A self-mirror with an unanswerable GPU still reads "itself",
        // not "cannot tell": the name equality is the whole diagnosis
        // whatever the backend can say, so it comes first.
        let map = HashMap::from([("A".into(), "A".into())]);
        let err = validate(&map, &names(), |_| None).unwrap_err();
        assert!(err.contains("itself"), "{err}");
    }

    #[test]
    fn a_missing_source_is_rejected_before_any_gpu_check() {
        // A source that is gone is diagnosed as gone, not as an unknown
        // GPU: presence is known from the enumeration alone, and the
        // GPU closure is never the authority on whether a head exists.
        let map = HashMap::from([("A".into(), "gone".into())]);
        let err = validate(&map, &names(), |_| None).unwrap_err();
        assert!(err.contains("mirror source gone does not exist"), "{err}");
    }

    #[test]
    fn an_empty_source_means_not_mirrored_not_a_missing_head() {
        // The request/config layer spells "not mirrored" as `Some("")`
        // (`config_apply`'s stale-mirror sweep, the save round-trip in
        // `state.rs`). An empty source that reaches the map is that
        // detach, not a head named "" that fails to exist — and it must
        // not poison validation of the real pairs beside it. An empty
        // *sink*, by contrast, names no head at all and stays missing.
        let map = HashMap::from([("A".into(), String::new())]);
        assert!(validate(&map, &names(), same_gpu).is_ok());
        let map = HashMap::from([("B".into(), String::new()), ("C".into(), "A".into())]);
        assert!(validate(&map, &names(), same_gpu).is_ok());
        let map = HashMap::from([(String::new(), "A".into())]);
        let err = validate(&map, &names(), same_gpu).unwrap_err();
        assert!(err.contains("mirror sink  does not exist"), "{err}");
    }

    #[test]
    fn an_empty_source_does_not_excuse_a_nameless_sink() {
        // The detach spelling is `(named sink) -> ""`. Two empty names are
        // not that: they are one nameless head paired with itself, and the
        // self-check must still see it rather than the detach skip.
        let map = HashMap::from([(String::new(), String::new())]);
        let err = validate(&map, &names(), same_gpu).unwrap_err();
        assert!(err.contains("cannot mirror itself"), "{err}");
    }

    #[test]
    fn a_missing_sink_is_rejected_before_any_gpu_check() {
        let map = HashMap::from([("gone".into(), "A".into())]);
        let err = validate(&map, &names(), |_| None).unwrap_err();
        assert!(err.contains("mirror sink gone does not exist"), "{err}");
    }

    #[test]
    fn accepts_several_sinks_on_one_source() {
        let map = HashMap::from([("B".into(), "A".into()), ("C".into(), "A".into())]);
        assert!(validate(&map, &names(), same_gpu).is_ok());
    }

    #[test]
    fn removing_a_sink_leaves_its_source_and_siblings_alone() {
        // A sink disappearing mid-reconfigure (unplugged, or a reload that
        // drops it) is not a source removal: nothing is promoted, and the
        // heads that mirror the same source stay mirrored on it.
        let mut map = HashMap::from([("B".into(), "A".into()), ("C".into(), "A".into())]);
        assert_eq!(remove(&mut map, "B", &names()), None);
        assert_eq!(map, HashMap::from([("C".into(), "A".into())]));
        assert!(validate(&map, &names(), same_gpu).is_ok());
    }

    #[test]
    fn removing_the_only_sink_promotes_nobody() {
        let mut map = HashMap::from([("B".into(), "A".into())]);
        assert_eq!(remove(&mut map, "B", &names()), None);
        assert!(map.is_empty());
    }

    #[test]
    fn removing_a_source_that_no_head_mirrors_is_a_no_op() {
        let mut map = HashMap::from([("B".into(), "A".into())]);
        assert_eq!(remove(&mut map, "D", &names()), None);
        assert_eq!(map, HashMap::from([("B".into(), "A".into())]));
    }

    #[test]
    fn source_removal_promotes_stable_sink() {
        let mut map = HashMap::from([("C".into(), "A".into()), ("B".into(), "A".into())]);
        assert_eq!(remove(&mut map, "A", &names()).as_deref(), Some("B"));
        assert_eq!(map, HashMap::from([("C".into(), "B".into())]));
    }

    #[test]
    fn source_removal_never_promotes_a_disabled_sink() {
        let mut map = HashMap::from([("C".into(), "A".into()), ("B".into(), "A".into())]);
        assert_eq!(remove(&mut map, "A", &HashSet::new()), None);
        assert!(map.is_empty());
    }

    #[test]
    fn source_removal_prefers_an_enabled_sink() {
        let mut map = HashMap::from([("B".into(), "A".into()), ("C".into(), "A".into())]);
        assert_eq!(
            remove(&mut map, "A", &HashSet::from(["C".into()])).as_deref(),
            Some("C")
        );
        assert_eq!(map, HashMap::from([("B".into(), "C".into())]));
    }

    #[test]
    fn removing_a_sink_that_was_also_a_source_promotes_its_sinks() {
        // `remove` is called with whatever head just went, sink or
        // source. A head that was itself mirroring another *and* had
        // heads mirroring it (only reachable through a map built
        // outside `validate`, e.g. mid-reconfigure) leaves its own
        // sinks behind: they are re-homed onto the promoted sink, not
        // left pointing at a gone head. Its own incoming edge goes too.
        let mut map = HashMap::from([("B".into(), "A".into()), ("C".into(), "B".into())]);
        assert_eq!(remove(&mut map, "B", &names()).as_deref(), Some("C"));
        assert!(map.is_empty());
        assert!(validate(&map, &names(), same_gpu).is_ok());
    }

    #[test]
    fn removing_the_source_in_the_middle_of_a_reconfigure_keeps_the_group_valid() {
        // The topology reconfigure walks head by head, detaching stale
        // mirrors before it attaches new ones. A source that goes away
        // between those steps must leave a group `validate` still accepts:
        // one head promoted to the desktop, the rest mirroring it.
        let mut map = HashMap::from([("C".into(), "A".into()), ("B".into(), "A".into())]);
        assert_eq!(remove(&mut map, "A", &names()).as_deref(), Some("B"));
        assert!(validate(&map, &names(), same_gpu).is_ok());
    }

    #[test]
    fn vrr_modes_are_conservative_and_independent() {
        assert!(!vrr_effective(VrrMode::Off, true, true));
        assert!(vrr_effective(VrrMode::Always, false, false));
        assert!(vrr_effective(VrrMode::Fullscreen, true, false));
        assert!(!vrr_effective(VrrMode::Fullscreen, false, true));
        assert!(vrr_effective(VrrMode::GameOrVideo, false, true));
        assert!(!vrr_effective(VrrMode::GameOrVideo, true, false));
    }
}
