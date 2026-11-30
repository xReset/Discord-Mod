//! Server rail ordering: drag to reorder, drop onto a server to make a folder.
//! Entries mirror Discord's `guild_folders`: a single server is a folder with no id.

use crate::model::GuildFolder;

/// What is being dragged on the rail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RailDrag {
    Guild(String),
    /// A whole folder, identified by its first server.
    Folder(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Zone {
    Before,
    After,
    Combine,
}

/// Where the drag was released: on a server icon, or on a folder as a whole.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropTarget {
    pub guild_id: String,
    /// True when the target is a collapsed folder icon (acts on the folder, not inside it).
    pub folder_level: bool,
    pub zone: Zone,
}

pub fn is_real_folder(f: &GuildFolder) -> bool {
    f.id.is_some() || f.guild_ids.len() > 1
}

/// Add servers missing from the folder list (new joins) as single entries and drop unknown ones.
pub fn normalize(folders: &mut Vec<GuildFolder>, guild_ids: &[String]) {
    for f in folders.iter_mut() {
        f.guild_ids.retain(|g| guild_ids.contains(g));
    }
    folders.retain(|f| !f.guild_ids.is_empty());
    for g in guild_ids {
        if !folders.iter().any(|f| f.guild_ids.contains(g)) {
            folders.push(single(g));
        }
    }
}

fn single(g: &str) -> GuildFolder {
    GuildFolder {
        id: None,
        name: None,
        color: None,
        guild_ids: vec![g.to_owned()],
    }
}

fn locate(folders: &[GuildFolder], guild: &str) -> Option<(usize, usize)> {
    folders.iter().enumerate().find_map(|(ei, f)| {
        f.guild_ids
            .iter()
            .position(|g| g == guild)
            .map(|ii| (ei, ii))
    })
}

/// Apply a drop. Returns true if the order changed.
pub fn apply(
    folders: &mut Vec<GuildFolder>,
    drag: &RailDrag,
    target: &DropTarget,
    new_folder_id: impl FnOnce() -> String,
) -> bool {
    let before = folders.clone();
    match drag {
        RailDrag::Guild(g) => {
            if *g == target.guild_id {
                return false;
            }
            let Some((src_e, src_i)) = locate(folders, g) else {
                return false;
            };
            folders[src_e].guild_ids.remove(src_i);
            if folders[src_e].guild_ids.is_empty() {
                folders.remove(src_e);
            }
            let Some((ei, ii)) = locate(folders, &target.guild_id) else {
                *folders = before;
                return false;
            };
            let in_folder = is_real_folder(&folders[ei]) && !target.folder_level;
            match target.zone {
                Zone::Combine if is_real_folder(&folders[ei]) => {
                    folders[ei].guild_ids.push(g.clone())
                }
                Zone::Combine => {
                    folders[ei] = GuildFolder {
                        id: Some(new_folder_id()),
                        name: None,
                        color: None,
                        guild_ids: vec![target.guild_id.clone(), g.clone()],
                    };
                }
                Zone::Before if in_folder => folders[ei].guild_ids.insert(ii, g.clone()),
                Zone::After if in_folder => folders[ei].guild_ids.insert(ii + 1, g.clone()),
                Zone::Before => folders.insert(ei, single(g)),
                Zone::After => folders.insert(ei + 1, single(g)),
            }
        }
        RailDrag::Folder(first) => {
            let Some((src_e, _)) = locate(folders, first) else {
                return false;
            };
            if folders[src_e].guild_ids.contains(&target.guild_id) {
                return false;
            }
            let moved = folders.remove(src_e);
            let Some((ei, _)) = locate(folders, &target.guild_id) else {
                *folders = before;
                return false;
            };
            let at = if target.zone == Zone::Before {
                ei
            } else {
                ei + 1
            };
            folders.insert(at, moved);
        }
    }
    *folders != before
}

/// Turn a folder back into single servers in place.
pub fn ungroup(folders: &mut Vec<GuildFolder>, first_guild: &str) {
    if let Some((ei, _)) = locate(folders, first_guild) {
        let f = folders.remove(ei);
        for (k, g) in f.guild_ids.iter().enumerate() {
            folders.insert(ei + k, single(g));
        }
    }
}

/// A random positive 31-bit folder id, as Discord's client generates.
pub fn random_folder_id() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(1, |d| d.as_nanos());
    (((nanos ^ (nanos >> 17)) % 0x7fff_fffe) + 1).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(f: &[GuildFolder]) -> Vec<Vec<&str>> {
        f.iter()
            .map(|f| f.guild_ids.iter().map(String::as_str).collect())
            .collect()
    }

    fn rail(groups: &[&[&str]]) -> Vec<GuildFolder> {
        groups
            .iter()
            .map(|g| GuildFolder {
                id: (g.len() > 1).then(|| "f".to_string()),
                name: None,
                color: None,
                guild_ids: g.iter().map(|s| s.to_string()).collect(),
            })
            .collect()
    }

    fn t(g: &str, zone: Zone) -> DropTarget {
        DropTarget {
            guild_id: g.into(),
            folder_level: false,
            zone,
        }
    }

    #[test]
    fn reorder_singles() {
        let mut f = rail(&[&["a"], &["b"], &["c"]]);
        assert!(apply(
            &mut f,
            &RailDrag::Guild("c".into()),
            &t("a", Zone::Before),
            || "n".into()
        ));
        assert_eq!(ids(&f), vec![vec!["c"], vec!["a"], vec!["b"]]);
        assert!(apply(
            &mut f,
            &RailDrag::Guild("c".into()),
            &t("b", Zone::After),
            || "n".into()
        ));
        assert_eq!(ids(&f), vec![vec!["a"], vec!["b"], vec!["c"]]);
    }

    #[test]
    fn combine_makes_folder_and_joins_folder() {
        let mut f = rail(&[&["a"], &["b"], &["c"]]);
        apply(
            &mut f,
            &RailDrag::Guild("b".into()),
            &t("a", Zone::Combine),
            || "new".into(),
        );
        assert_eq!(ids(&f), vec![vec!["a", "b"], vec!["c"]]);
        assert_eq!(f[0].id.as_deref(), Some("new"));
        apply(
            &mut f,
            &RailDrag::Guild("c".into()),
            &t("b", Zone::Combine),
            || "x".into(),
        );
        assert_eq!(ids(&f), vec![vec!["a", "b", "c"]]);
    }

    #[test]
    fn drag_out_of_folder_and_move_folder() {
        let mut f = rail(&[&["a", "b"], &["c"]]);
        apply(
            &mut f,
            &RailDrag::Guild("b".into()),
            &t("c", Zone::After),
            || "n".into(),
        );
        assert_eq!(ids(&f), vec![vec!["a"], vec!["c"], vec!["b"]]);
        let mut f = rail(&[&["a", "b"], &["c"]]);
        apply(
            &mut f,
            &RailDrag::Folder("a".into()),
            &t("c", Zone::After),
            || "n".into(),
        );
        assert_eq!(ids(&f), vec![vec!["c"], vec!["a", "b"]]);
        ungroup(&mut f, "a");
        assert_eq!(ids(&f), vec![vec!["c"], vec!["a"], vec!["b"]]);
    }

    #[test]
    fn normalize_adds_and_drops() {
        let mut f = rail(&[&["a", "gone"], &["b"]]);
        normalize(&mut f, &["a".into(), "b".into(), "new".into()]);
        assert_eq!(ids(&f), vec![vec!["a"], vec!["b"], vec!["new"]]);
    }
}
