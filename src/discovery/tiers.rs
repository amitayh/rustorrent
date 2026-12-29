//! Decides which of a torrent's trackers are used together.

use log::{info, warn};
use rand::Rng;
use rand::seq::SliceRandom;
use url::Url;

use crate::metainfo::Visibility;

/// Splits the trackers into groups, and leaves out those that we don't support. All
/// groups announce at the same time, but each uses one tracker at a time, starting with
/// the first.
///
/// Every tier is a group. But a private torrent may use only one tracker at a time
/// (BEP 27), so there all tiers together are one.
pub fn groups(
    mut tiers: Vec<Vec<Url>>,
    visibility: Visibility,
    rng: &mut impl Rng,
) -> Vec<Vec<Url>> {
    for tier in &mut tiers {
        tier.retain(is_supported);
        tier.shuffle(rng);
    }
    let mut groups = match visibility {
        Visibility::Public => tiers,
        Visibility::Private => vec![tiers.concat()],
    };
    groups.retain(|group| !group.is_empty());
    if groups.is_empty() && visibility == Visibility::Private {
        warn!("the torrent is private and has no tracker that we can use, so we can't find peers");
    }
    groups
}

fn is_supported(tracker: &Url) -> bool {
    match tracker.scheme() {
        "http" | "https" => true,
        // Not the whole URL, which may hold a passkey
        scheme => {
            info!("left out a tracker, because we don't support {scheme}");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use log::Level;
    use rand::SeedableRng;
    use rand::rngs::StdRng;

    use super::*;
    use crate::fixtures::Log;

    fn rng() -> StdRng {
        StdRng::seed_from_u64(0)
    }

    /// One tracker on each host
    fn on<const N: usize>(hosts: [&str; N]) -> Vec<Url> {
        let tracker = |host| format!("http://{host}/announce").parse().unwrap();
        hosts.map(tracker).to_vec()
    }

    /// The results of many tries with `a` and `b` in the first tier, and `c` in the second
    fn all_groups(visibility: Visibility) -> HashSet<Vec<Vec<Url>>> {
        let mut rng = rng();
        let tiers = vec![on(["a", "b"]), on(["c"])];
        (0..100)
            .map(|_| groups(tiers.clone(), visibility, &mut rng))
            .collect()
    }

    #[test]
    fn every_tier_of_a_public_torrent_is_a_group_in_random_order() {
        assert_eq!(
            all_groups(Visibility::Public),
            HashSet::from([
                vec![on(["a", "b"]), on(["c"])],
                vec![on(["b", "a"]), on(["c"])],
            ])
        );
    }

    #[test]
    fn a_private_torrent_has_one_group_with_the_tiers_in_order() {
        assert_eq!(
            all_groups(Visibility::Private),
            HashSet::from([vec![on(["a", "b", "c"])], vec![on(["b", "a", "c"])]])
        );
    }

    #[test]
    fn trackers_that_we_dont_support_are_left_out() {
        let log = Log::start();
        let http: Url = "http://a/announce".parse().unwrap();
        let https: Url = "https://b/announce".parse().unwrap();
        let other: Url = "gopher://c/0cc175b9c0f1b6a8".parse().unwrap();
        let tiers = vec![
            vec![http.clone(), other.clone()],
            vec![other],
            vec![https.clone()],
        ];

        let groups = groups(tiers, Visibility::Public, &mut rng());

        assert_eq!(groups, [[http], [https]]);
        assert_eq!(log.levels_of("gopher"), [Level::Info; 2]);
        assert!(log.levels_of("0cc175b9c0f1b6a8").is_empty());
    }

    #[test]
    fn a_private_torrent_without_trackers_is_worth_a_warning() {
        let log = Log::start();
        let warnings = || log.levels_of("no tracker that we can use");
        let tiers = || vec![vec!["ftp://a/announce".parse().unwrap()]];

        assert!(groups(tiers(), Visibility::Public, &mut rng()).is_empty());
        assert!(warnings().is_empty());

        assert!(groups(tiers(), Visibility::Private, &mut rng()).is_empty());
        assert_eq!(warnings(), [Level::Warn]);
    }
}
