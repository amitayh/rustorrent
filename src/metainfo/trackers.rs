use std::collections::HashSet;

use anyhow::Result;
use log::warn;
use url::Url;

use crate::bencoding::Value;

/// Takes the trackers out of a `.torrent` file. `announce-list` goes before `announce`
/// (BEP 12). Trackers that we can't use are left out, and so are repeated ones.
pub fn parse(torrent: &mut Value) -> Result<Vec<Vec<Url>>> {
    let list = torrent.try_remove_entry("announce-list")?;
    let single = torrent.try_remove_entry("announce")?;
    let tiers = read_tiers(list.map(items).unwrap_or_default());
    if !tiers.is_empty() {
        return Ok(tiers);
    }
    Ok(read_tiers(single.map(|url| Value::List(vec![url]))))
}

fn items(list: Value) -> Vec<Value> {
    list.try_into().unwrap_or_else(|err| {
        warn!("ignoring a list of trackers: {err:#}");
        Vec::new()
    })
}

/// Tiers without a tracker that we can use are left out.
fn read_tiers(tiers: impl IntoIterator<Item = Value>) -> Vec<Vec<Url>> {
    let mut seen = HashSet::new();
    tiers
        .into_iter()
        .map(|tier| {
            let urls = items(tier).into_iter().filter_map(usable);
            urls.filter(|url| seen.insert(url.clone())).collect()
        })
        .filter(|tier: &Vec<Url>| !tier.is_empty())
        .collect()
}

/// The URL, if we can announce to it. The log doesn't get all of it, because it may
/// hold a passkey.
fn usable(url: Value) -> Option<Url> {
    let url = String::try_from(url).and_then(|url| Ok(Url::parse(url.trim())?));
    match url {
        Ok(url) => match url.scheme() {
            "http" | "https" | "udp" => Some(url),
            scheme => {
                warn!("ignoring a tracker: {scheme} is not supported");
                None
            }
        },
        Err(err) => {
            warn!("ignoring a tracker: {err:#}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tier(urls: &[&str]) -> Value {
        Value::List(urls.iter().map(|url| Value::string(url)).collect())
    }

    fn parsed(mut torrent: Value) -> Vec<Vec<String>> {
        let tiers = parse(&mut torrent).unwrap();
        let strings = |tier: Vec<Url>| tier.iter().map(Url::to_string).collect();
        tiers.into_iter().map(strings).collect()
    }

    #[test]
    fn the_list_goes_before_the_single_tracker() {
        let list = Value::list()
            .with_value(tier(&["http://a/x", "udp://b:1/x"]))
            .with_value(tier(&["https://c/x"]));
        let torrent = Value::dictionary()
            .with_entry("announce", Value::string("http://d/x"))
            .with_entry("announce-list", list);

        let expected = vec![vec!["http://a/x", "udp://b:1/x"], vec!["https://c/x"]];
        assert_eq!(parsed(torrent), expected);
    }

    #[test]
    fn what_we_cant_use_is_left_out() {
        let list = Value::list()
            .with_value(tier(&["wss://a/x", "not a url", "http://b/x"]))
            .with_value(Value::Integer(1))
            .with_value(tier(&["http://b/x"]))
            .with_value(tier(&[]));
        let torrent = Value::dictionary().with_entry("announce-list", list);

        assert_eq!(parsed(torrent), vec![vec!["http://b/x"]]);
    }

    #[test]
    fn a_list_without_a_usable_tracker_leaves_the_single_one() {
        for list in [Value::list(), Value::Integer(1), tier(&["http://a/x"])] {
            let torrent = Value::dictionary()
                .with_entry("announce", Value::string("http://d/x"))
                .with_entry("announce-list", list);
            assert_eq!(parsed(torrent), vec![vec!["http://d/x"]]);
        }
    }

    #[test]
    fn a_torrent_needs_no_tracker() {
        assert!(parsed(Value::dictionary()).is_empty());
    }
}
