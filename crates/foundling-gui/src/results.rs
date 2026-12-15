//! Grouping, filtering and selection of found items for the results screen.
//! Pure logic: no Slint types, so it is tested without a display.

use std::collections::{BTreeMap, HashSet};

use foundling_api::{FileKind, FoundItem, ItemId, ItemState};

use crate::format::{self, Date, Noun};
use crate::tr::{tr, trf, trn};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GroupBy {
    #[default]
    Folder,
    Date,
    All,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QualityFilter {
    #[default]
    All,
    /// Whole files whose names weren't guessed (nor tiny previews).
    Complete,
    /// Earlier copies from snapshots / Shadow Copies.
    Earlier,
    /// Videos whose index can be rebuilt.
    Repairable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SortBy {
    #[default]
    DateNewest,
    DateOldest,
    SizeLargest,
    NameAsc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ViewMode {
    #[default]
    Grid,
    List,
}

/// Tab order on the results screen.
pub const KIND_ORDER: [FileKind; 6] =
    [FileKind::Photo, FileKind::Video, FileKind::Audio, FileKind::Document, FileKind::Archive, FileKind::Other];

/// Stable identity for a result group, independent of localized display title.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum GroupKey {
    All,
    Folder(String),
    TopFolder,
    ByContent,
    Date(Date),
    DateUnknown,
}

/// One heading and the items under it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Group {
    pub key: GroupKey,
    pub title: String,
    /// Shown after the count, e.g. "names lost".
    pub note: Option<&'static str>,
    pub items: Vec<ItemId>,
}

/// What the person sees on the results screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Filter {
    pub kind: FileKind,
    pub group_by: GroupBy,
    pub quality: QualityFilter,
    pub sort_by: SortBy,
    pub hide_tiny: bool,
    pub query: String,
}

impl Default for Filter {
    fn default() -> Self {
        Self {
            kind: FileKind::Photo,
            group_by: GroupBy::Folder,
            quality: QualityFilter::All,
            sort_by: SortBy::DateNewest,
            hide_tiny: true,
            query: String::new(),
        }
    }
}

pub fn is_complete(it: &FoundItem) -> bool {
    !it.tiny && !it.name_only && it.state == ItemState::Complete && !it.name_guessed
}

fn matches_quality(it: &FoundItem, q: QualityFilter) -> bool {
    match q {
        QualityFilter::All => true,
        QualityFilter::Complete => is_complete(it),
        QualityFilter::Earlier => it.earlier_version.is_some(),
        QualityFilter::Repairable => it.repairable,
    }
}

fn matches_query(it: &FoundItem, terms: &[String]) -> bool {
    if terms.is_empty() {
        return true;
    }
    let name = it.name.to_ascii_lowercase();
    let folder = it.folder.as_deref().unwrap_or("").to_ascii_lowercase();
    let camera = it.camera.as_deref().unwrap_or("").to_ascii_lowercase();
    terms.iter().all(|t| name.contains(t) || folder.contains(t) || camera.contains(t))
}

fn query_terms(query: &str) -> Vec<String> {
    query.split_whitespace().map(str::to_ascii_lowercase).filter(|t| !t.is_empty()).collect()
}

fn shown_with_terms(it: &FoundItem, f: &Filter, terms: &[String]) -> bool {
    it.kind == f.kind && !(f.hide_tiny && it.tiny) && matches_quality(it, f.quality) && matches_query(it, terms)
}

/// Kinds that have at least one item, in tab order, with how many are shown.
#[cfg_attr(not(test), allow(dead_code))]
pub fn tabs(items: &[FoundItem], hide_tiny: bool) -> Vec<(FileKind, usize)> {
    tabs_matching(items, hide_tiny, QualityFilter::All, "")
}

/// Kinds that have at least one item, in tab order, with how many match the
/// active tiny toggle, quality filter, and search query.
pub fn tabs_matching(
    items: &[FoundItem],
    hide_tiny: bool,
    quality: QualityFilter,
    query: &str,
) -> Vec<(FileKind, usize)> {
    let terms = query_terms(query);
    KIND_ORDER
        .iter()
        .filter_map(|&k| {
            let any = items.iter().any(|i| i.kind == k);
            any.then(|| {
                (
                    k,
                    items
                        .iter()
                        .filter(|i| {
                            i.kind == k
                                && !(hide_tiny && i.tiny)
                                && matches_quality(i, quality)
                                && matches_query(i, &terms)
                        })
                        .count(),
                )
            })
        })
        .collect()
}

fn sort_items(slice: &mut [&FoundItem], by: SortBy) {
    match by {
        SortBy::DateNewest => slice.sort_by(|a, b| {
            a.date
                .is_none()
                .cmp(&b.date.is_none())
                .then_with(|| b.date.as_deref().cmp(&a.date.as_deref()))
                .then_with(|| a.id.cmp(&b.id))
        }),
        SortBy::DateOldest => slice.sort_by(|a, b| {
            a.date
                .is_none()
                .cmp(&b.date.is_none())
                .then_with(|| a.date.as_deref().cmp(&b.date.as_deref()))
                .then_with(|| a.id.cmp(&b.id))
        }),
        SortBy::SizeLargest => slice.sort_by(|a, b| b.size.cmp(&a.size).then_with(|| a.id.cmp(&b.id))),
        SortBy::NameAsc => slice.sort_by(|a, b| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
                .then_with(|| a.name.cmp(&b.name))
                .then_with(|| a.id.cmp(&b.id))
        }),
    }
}

/// Groups the shown items. Named folders come first (alphabetically), files
/// found by content last. Date groups order newest-first (or oldest-first when
/// `SortBy::DateOldest`), with unknown dates last.
pub fn groups(items: &[FoundItem], f: &Filter) -> Vec<Group> {
    let terms = query_terms(&f.query);
    let shown_items = items.iter().filter(|i| shown_with_terms(i, f, &terms));
    match f.group_by {
        GroupBy::All => {
            let mut list: Vec<&FoundItem> = shown_items.collect();
            if list.is_empty() {
                return vec![];
            }
            sort_items(&mut list, f.sort_by);
            vec![Group {
                key: GroupKey::All,
                title: tr("All").into(),
                note: None,
                items: list.into_iter().map(|i| i.id).collect(),
            }]
        }
        GroupBy::Folder => {
            let mut named: BTreeMap<String, Vec<&FoundItem>> = BTreeMap::new();
            let mut content = Vec::new();
            for i in shown_items {
                match &i.folder {
                    Some(folder) => named.entry(folder.clone()).or_default().push(i),
                    None => content.push(i),
                }
            }
            let mut out: Vec<Group> = named
                .into_iter()
                .map(|(title, mut list)| {
                    sort_items(&mut list, f.sort_by);
                    let (key, title) = if title.is_empty() {
                        (GroupKey::TopFolder, tr("Top folder").into())
                    } else {
                        (GroupKey::Folder(title.clone()), title)
                    };
                    Group { key, title, note: None, items: list.into_iter().map(|i| i.id).collect() }
                })
                .collect();
            if !content.is_empty() {
                sort_items(&mut content, f.sort_by);
                out.push(Group {
                    key: GroupKey::ByContent,
                    title: tr("Found by content").into(),
                    note: Some(tr("names lost")),
                    items: content.into_iter().map(|i| i.id).collect(),
                });
            }
            out
        }
        GroupBy::Date => {
            let mut dated: BTreeMap<Date, Vec<&FoundItem>> = BTreeMap::new();
            let mut unknown = Vec::new();
            for i in shown_items {
                match i.date.as_deref().and_then(Date::parse) {
                    Some(d) => dated.entry(d).or_default().push(i),
                    None => unknown.push(i),
                }
            }
            let pairs: Vec<(Date, Vec<&FoundItem>)> = if f.sort_by == SortBy::DateOldest {
                dated.into_iter().collect()
            } else {
                dated.into_iter().rev().collect()
            };
            let mut out: Vec<Group> = pairs
                .into_iter()
                .map(|(d, mut list)| {
                    sort_items(&mut list, f.sort_by);
                    Group {
                        key: GroupKey::Date(d),
                        title: d.long(),
                        note: None,
                        items: list.into_iter().map(|i| i.id).collect(),
                    }
                })
                .collect();
            if !unknown.is_empty() {
                sort_items(&mut unknown, f.sort_by);
                out.push(Group {
                    key: GroupKey::DateUnknown,
                    title: tr("Date unknown").into(),
                    note: None,
                    items: unknown.into_iter().map(|i| i.id).collect(),
                });
            }
            out
        }
    }
}

/// Every item ID across `groups` in display order.
pub fn visible_ids(groups: &[Group]) -> Vec<ItemId> {
    groups.iter().flat_map(|g| g.items.iter().copied()).collect()
}

/// Every item ID currently shown under `f` that is complete (not tiny, not
/// damaged, not name-guessed, not carved without name).
pub fn intact_ids(items: &[FoundItem], f: &Filter) -> Vec<ItemId> {
    let terms = query_terms(&f.query);
    items.iter().filter(|i| shown_with_terms(i, f, &terms) && is_complete(i)).map(|i| i.id).collect()
}

/// Select every item of a group, or deselect them all if all are selected.
pub fn toggle_group(selection: &mut HashSet<ItemId>, group: &[ItemId]) {
    if group.iter().all(|id| selection.contains(id)) {
        for id in group {
            selection.remove(id);
        }
    } else {
        selection.extend(group.iter().copied());
    }
}

/// Whether an item should be pre-selected, given what the person said matters.
/// `matters` empty means everything.
pub fn preselect(it: &FoundItem, matters: &[FileKind]) -> bool {
    !it.tiny && !it.name_only && (matters.is_empty() || matters.contains(&it.kind))
}

/// The headline and sentence above the results.
pub fn summary(items: &[FoundItem], matters: &[FileKind], hide_tiny: bool) -> (String, String) {
    let real: Vec<&FoundItem> = items.iter().filter(|i| !hide_tiny || !i.tiny).collect();
    let in_folder = real.iter().filter(|i| i.folder.is_some()).count();
    let guessed = real.iter().filter(|i| i.folder.is_some() && i.name_guessed).count();
    let named = in_folder - guessed;
    let carved = real.len() - in_folder;
    let title = if real.is_empty() {
        tr("We didn't find any files").to_string()
    } else {
        trn("We found {n} file", "We found {n} files", real.len(), &[])
    };
    if real.is_empty() {
        let sub = tr(
            "Nothing that could be brought back turned up on this drive. Try the other places listed under Get help, or ask the community.",
        );
        return (title, sub.into());
    }
    let mut parts: Vec<String> = vec![];
    if named > 0 {
        parts.push(trn("{n} still has its name and folder.", "{n} still have their names and folders.", named, &[]));
    }
    if guessed > 0 {
        parts.push(trn(
            "{n} has a name Foundling matched to it by where it was stored. Check it before relying on it.",
            "{n} have names Foundling matched to them by where they were stored. Check them before relying on them.",
            guessed,
            &[],
        ));
    }
    if carved > 0 {
        parts.push(trn(
            "{n} was found by content, so its name is lost.",
            "{n} were found by content, so their names are lost.",
            carved,
            &[],
        ));
    }
    if !matters.is_empty() {
        let pre: Vec<FileKind> = matters.iter().copied().filter(|k| real.iter().any(|i| i.kind == *k)).collect();
        if !pre.is_empty() {
            let words = capitalise(&format::matters_words(&pre));
            parts.push(trf("{what} are already selected, since you said those matter most.", &[("what", &words)]));
        }
    }
    (title, parts.join(" "))
}

fn capitalise(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

/// Short badge text and tone (0 neutral, 1 found, 2 bad, 3 ok).
pub fn badge(it: &FoundItem) -> (&'static str, i32) {
    if it.tiny {
        (tr("Tiny preview image"), 0)
    } else if it.name_only {
        (tr("Overwritten"), 2)
    } else {
        match it.state {
            ItemState::Unverified => (tr("Unverified"), 1),
            ItemState::MayBeDamaged => (tr("May be damaged"), 2),
            ItemState::NameLost => (tr("Name lost"), 1),
            // The contents look whole, but the name is a guess: not "Complete".
            ItemState::Complete if it.name_guessed => (tr("Name is a guess"), 1),
            // Whole, but not the file as it is now.
            ItemState::Complete if it.earlier_version.is_some() => (tr("Earlier version"), 1),
            ItemState::Complete => (tr("Looks complete"), 3),
        }
    }
}

/// The sentence in the preview panel that explains an item's state.
pub fn explain(it: &FoundItem, noun: Noun) -> String {
    let mut s = explain_state(it, noun);
    if it.reassembled && !it.tiny && matches!(it.state, ItemState::Complete | ItemState::NameLost) {
        s = if it.pieces > 2 {
            trf(
                "{state} It was stored in {pieces} pieces; Foundling found them all and put them back together.",
                &[("state", &s), ("pieces", &it.pieces)],
            )
        } else {
            trf(
                "{state} It was stored in two pieces; Foundling found both and put them back together.",
                &[("state", &s)],
            )
        };
    }
    if let Some(when) = &it.earlier_version
        && !it.tiny
    {
        s = match Date::parse(when) {
            Some(d) => trf(
                "{state} It's the version from {date}, from an earlier copy Windows kept.",
                &[("state", &s), ("date", &d.long())],
            ),
            None => trf("{state} It's an earlier version, from a copy Windows kept.", &[("state", &s)]),
        };
    }
    if it.name_guessed && it.state == ItemState::MayBeDamaged {
        s = trf(
            "{state} Its name was matched to it by where it was stored, so check the name before relying on it.",
            &[("state", &s)],
        );
    }
    s
}

fn explain_state(it: &FoundItem, noun: Noun) -> String {
    if it.tiny {
        return tr("A small preview image a camera or app made. Usually not worth saving.").into();
    }
    if it.name_only {
        return tr("Only its name and folder entry remain. Its file data was overwritten and cannot be recovered.")
            .into();
    }
    match it.state {
        _ if it.repairable => tr(
            "This video won't play as it is: the part that tells players where its pictures and sound are is missing or damaged. Foundling can try to repair it.",
        )
        .into(),
        ItemState::Unverified => tr("Foundling could not check all the contents. Save a copy and open it before relying on it.").into(),
        ItemState::MayBeDamaged if it.kind == FileKind::Photo => tr(
            "Part of this file was overwritten or couldn't be read. The grey area at the bottom is missing. The rest is fine, so it's still worth saving.",
        )
        .into(),
        ItemState::MayBeDamaged => tr(
            "Part of this file was overwritten or couldn't be read. The rest is fine, so it's still worth saving.",
        )
        .into(),
        ItemState::NameLost if it.date.is_some() && it.kind == FileKind::Photo => noun
            .pick(
                tr("Its original name was lost. Foundling named it after where it was found on the card, and the date comes from inside the photo."),
                tr("Its original name was lost. Foundling named it after where it was found on the stick, and the date comes from inside the photo."),
                tr("Its original name was lost. Foundling named it after where it was found on the drive, and the date comes from inside the photo."),
            )
            .into(),
        ItemState::NameLost if it.date.is_some() => noun
            .pick(
                tr("Its original name was lost. Foundling named it after where it was found on the card, and the date comes from inside the file."),
                tr("Its original name was lost. Foundling named it after where it was found on the stick, and the date comes from inside the file."),
                tr("Its original name was lost. Foundling named it after where it was found on the drive, and the date comes from inside the file."),
            )
            .into(),
        ItemState::NameLost => noun
            .pick(
                tr("Its original name was lost. Foundling named it after where it was found on the card."),
                tr("Its original name was lost. Foundling named it after where it was found on the stick."),
                tr("Its original name was lost. Foundling named it after where it was found on the drive."),
            )
            .into(),
        ItemState::Complete if it.name_guessed => tr(
            "The contents look complete. The record linking its name to it was erased, so Foundling matched the name to this file by where it was stored. Check it before relying on it.",
        )
        .into(),
        ItemState::Complete => tr("The file looks complete. Open the saved copy to check its contents.").into(),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn item(id: u32, kind: FileKind, folder: Option<&str>, date: Option<&str>, tiny: bool) -> FoundItem {
        FoundItem {
            volume_offset: None,
            id: ItemId(id),
            kind,
            name: format!("f{id}"),
            folder: folder.map(Into::into),
            size: 1000,
            state: if folder.is_some() { ItemState::Complete } else { ItemState::NameLost },
            date: date.map(Into::into),
            camera: None,
            tiny,
            reassembled: false,
            pieces: 0,
            name_guessed: false,
            repairable: false,
            earlier_version: None,
            name_only: false,
        }
    }

    fn sample() -> Vec<FoundItem> {
        vec![
            item(0, FileKind::Photo, Some("DCIM/100CANON"), Some("2026-06-13T12:00:00"), false),
            item(1, FileKind::Photo, None, Some("2026-06-06T10:00:00"), false),
            item(2, FileKind::Photo, Some("DCIM/100CANON"), Some("2026-06-14T09:00:00"), false),
            item(3, FileKind::Photo, None, None, true),
            item(4, FileKind::Video, Some("DCIM/100CANON"), None, false),
            item(5, FileKind::Photo, Some("A"), None, false),
        ]
    }

    #[test]
    fn groups_by_folder_put_content_last() {
        let f = Filter {
            kind: FileKind::Photo,
            group_by: GroupBy::Folder,
            sort_by: SortBy::DateOldest,
            hide_tiny: true,
            ..Filter::default()
        };
        let g = groups(&sample(), &f);
        let titles: Vec<&str> = g.iter().map(|g| g.title.as_str()).collect();
        assert_eq!(titles, ["A", "DCIM/100CANON", "Found by content"]);
        assert_eq!(g[1].items, [ItemId(0), ItemId(2)]);
        assert_eq!(g[2].items, [ItemId(1)]);
        assert_eq!(g[2].note, Some("names lost"));
        let f = Filter { hide_tiny: false, ..f };
        assert_eq!(groups(&sample(), &f)[2].items, [ItemId(1), ItemId(3)]);
    }

    #[test]
    fn groups_by_date_oldest_first_unknown_last() {
        let f = Filter {
            kind: FileKind::Photo,
            group_by: GroupBy::Date,
            sort_by: SortBy::DateOldest,
            hide_tiny: true,
            ..Filter::default()
        };
        let g = groups(&sample(), &f);
        let titles: Vec<&str> = g.iter().map(|g| g.title.as_str()).collect();
        assert_eq!(titles, ["Sat 6 Jun 2026", "Sat 13 Jun 2026", "Sun 14 Jun 2026", "Date unknown"]);

        let f_newest = Filter { sort_by: SortBy::DateNewest, ..f };
        let g_newest = groups(&sample(), &f_newest);
        let newest_titles: Vec<&str> = g_newest.iter().map(|g| g.title.as_str()).collect();
        assert_eq!(newest_titles, ["Sun 14 Jun 2026", "Sat 13 Jun 2026", "Sat 6 Jun 2026", "Date unknown"]);
    }

    #[test]
    fn all_and_tabs() {
        let f = Filter { kind: FileKind::Video, group_by: GroupBy::All, hide_tiny: true, ..Filter::default() };
        assert_eq!(groups(&sample(), &f)[0].items, [ItemId(4)]);
        assert_eq!(tabs(&sample(), true), [(FileKind::Photo, 4), (FileKind::Video, 1)]);
        assert_eq!(tabs(&sample(), false), [(FileKind::Photo, 5), (FileKind::Video, 1)]);
        let f = Filter { kind: FileKind::Document, group_by: GroupBy::All, hide_tiny: true, ..Filter::default() };
        assert!(groups(&sample(), &f).is_empty());
    }

    #[test]
    fn name_only_items_are_badged_explained_and_not_preselected() {
        let mut it = item(9, FileKind::Photo, Some("DCIM"), None, false);
        it.name_only = true;
        assert!(!is_complete(&it));
        assert!(!preselect(&it, &[]));
        assert!(!preselect(&it, &[FileKind::Photo]));
        assert_eq!(badge(&it), ("Overwritten", 2));
        assert!(explain(&it, Noun::Card).contains("overwritten"));
    }

    #[test]
    fn search_quality_sort_and_bulk_helpers() {
        let mut items = sample();
        items[0].name = "IMG_0002.JPG".into();
        items[0].size = 500;
        items[0].camera = Some("Canon".into());
        items[1].name = "found_0001.jpg".into();
        items[1].size = 3000;
        items[2].name = "IMG_0001.JPG".into();
        items[2].size = 2000;
        items[2].earlier_version = Some("2026-06-14T08:00:00".into());
        items[4].repairable = true;
        items[5].name_guessed = true;

        // Multi-term query across name/folder/camera
        let f_q = Filter { query: "canon 0001".into(), ..Filter::default() };
        let g_q = groups(&items, &f_q);
        assert_eq!(visible_ids(&g_q), [ItemId(2)]);
        assert_eq!(
            tabs_matching(&items, true, QualityFilter::All, "canon"),
            [(FileKind::Photo, 2), (FileKind::Video, 1)]
        );

        // Quality filters
        let f_complete = Filter { quality: QualityFilter::Complete, group_by: GroupBy::All, ..Filter::default() };
        assert_eq!(visible_ids(&groups(&items, &f_complete)), [ItemId(2), ItemId(0)]);
        assert_eq!(intact_ids(&items, &Filter::default()), [ItemId(0), ItemId(2)]);

        let f_earlier = Filter { quality: QualityFilter::Earlier, group_by: GroupBy::All, ..Filter::default() };
        assert_eq!(visible_ids(&groups(&items, &f_earlier)), [ItemId(2)]);

        let f_repair = Filter {
            kind: FileKind::Video,
            quality: QualityFilter::Repairable,
            group_by: GroupBy::All,
            ..Filter::default()
        };
        assert_eq!(visible_ids(&groups(&items, &f_repair)), [ItemId(4)]);

        // Sort largest & name ascending
        let f_size = Filter { group_by: GroupBy::All, sort_by: SortBy::SizeLargest, ..Filter::default() };
        assert_eq!(visible_ids(&groups(&items, &f_size)), [ItemId(1), ItemId(2), ItemId(5), ItemId(0)]);

        let f_name = Filter { group_by: GroupBy::All, sort_by: SortBy::NameAsc, ..Filter::default() };
        assert_eq!(visible_ids(&groups(&items, &f_name)), [ItemId(5), ItemId(1), ItemId(2), ItemId(0)]);
    }

    #[test]
    fn select_all_toggles() {
        let mut sel = HashSet::new();
        let g = [ItemId(1), ItemId(2)];
        sel.insert(ItemId(1));
        toggle_group(&mut sel, &g);
        assert_eq!(sel.len(), 2);
        toggle_group(&mut sel, &g);
        assert!(sel.is_empty());
    }

    #[test]
    fn preselection_follows_what_matters() {
        let s = sample();
        assert!(preselect(&s[0], &[FileKind::Photo]));
        assert!(!preselect(&s[4], &[FileKind::Photo]));
        assert!(!preselect(&s[3], &[]));
        assert!(preselect(&s[4], &[]));
    }

    #[test]
    fn summary_wording() {
        let (t, s) = summary(&sample(), &[FileKind::Photo], true);
        assert_eq!(t, "We found 5 files");
        assert_eq!(
            s,
            "4 still have their names and folders. 1 was found by content, so its name is lost. \
             Photos are already selected, since you said those matter most."
        );
        let (t, _) = summary(&[], &[], true);
        assert_eq!(t, "We didn't find any files");
    }

    #[test]
    fn explanations() {
        let mut it = item(1, FileKind::Photo, None, Some("2026-06-06T10:00:00"), false);
        assert!(explain(&it, Noun::Card).ends_with("on the card, and the date comes from inside the photo."));
        it.state = ItemState::Unverified;
        it.reassembled = true;
        assert!(!is_complete(&it));
        assert_eq!(badge(&it), ("Unverified", 1));
        assert!(explain(&it, Noun::Card).contains("could not check"));
        assert!(!explain(&it, Noun::Card).contains("found both"));
        it.state = ItemState::MayBeDamaged;
        assert!(explain(&it, Noun::Card).contains("grey area"));
        assert_eq!(badge(&it), ("May be damaged", 2));
        it.state = ItemState::Complete;
        it.reassembled = true;
        assert!(
            explain(&it, Noun::Card)
                .ends_with("stored in two pieces; Foundling found both and put them back together.")
        );
        // Sessions from before piece counts say 0: still two pieces.
        it.pieces = 2;
        assert!(
            explain(&it, Noun::Card)
                .ends_with("stored in two pieces; Foundling found both and put them back together.")
        );
        it.pieces = 4;
        assert!(
            explain(&it, Noun::Card)
                .ends_with("stored in 4 pieces; Foundling found them all and put them back together.")
        );
    }

    /// A name matched by position is shown as a guess everywhere: badge,
    /// explanation and summary. Nothing calls it "complete" or "original".
    #[test]
    fn a_name_matched_by_position_is_a_guess() {
        let mut it = item(1, FileKind::Photo, Some("Pictures"), Some("2026-06-06T10:00:00"), false);
        it.state = ItemState::Complete;
        it.name_guessed = true;
        assert_eq!(badge(&it), ("Name is a guess", 1));
        let say = explain(&it, Noun::Drive);
        assert!(say.contains("by where it was stored") && say.contains("Check it before relying on it"), "{say}");
        assert!(!say.contains("original name"), "{say}");
        it.state = ItemState::MayBeDamaged;
        assert_eq!(badge(&it).0, "May be damaged");
        assert!(explain(&it, Noun::Drive).ends_with("check the name before relying on it."));

        let mut items = sample();
        items[0].name_guessed = true;
        let (_, s) = summary(&items, &[], true);
        assert!(s.starts_with("3 still have their names and folders. 1 has a name Foundling matched"), "{s}");

        let de = crate::tr::languages().iter().find(|l| l.code == "de").unwrap();
        it.state = ItemState::Complete;
        let ((tag, say), missed) = crate::tr::in_language(de, || (badge(&it).0, explain(&it, Noun::Drive)));
        assert!(missed.is_empty(), "{missed:?}");
        assert_ne!(tag, "Name is a guess");
        assert!(!say.is_empty());
    }

    /// An earlier version from a copy Windows kept says so, with the date.
    #[test]
    fn an_earlier_version_says_when_it_is_from() {
        let mut it = item(1, FileKind::Document, Some("Documents"), Some("2026-10-30T09:00:00"), false);
        it.state = ItemState::Complete;
        it.earlier_version = Some("2026-11-03T14:02:11".into());
        assert_eq!(badge(&it), ("Earlier version", 1));
        let say = explain(&it, Noun::Drive);
        assert!(say.ends_with("It's the version from Tue 3 Nov 2026, from an earlier copy Windows kept."), "{say}");
        it.earlier_version = Some(String::new());
        assert!(explain(&it, Noun::Drive).ends_with("It's an earlier version, from a copy Windows kept."));
        it.state = ItemState::MayBeDamaged;
        assert_eq!(badge(&it).0, "May be damaged");

        for code in ["de", "fr", "es", "nl"] {
            let lang = crate::tr::languages().iter().find(|l| l.code == code).unwrap();
            it.state = ItemState::Complete;
            it.earlier_version = Some("2026-11-03T14:02:11".into());
            let ((tag, say), missed) = crate::tr::in_language(lang, || (badge(&it).0, explain(&it, Noun::Drive)));
            assert!(missed.is_empty(), "{code}: {missed:?}");
            assert_ne!(tag, "Earlier version", "{code}");
            assert!(say.contains("2026"), "{code}: {say}");
        }
    }
}
