//! Bind a local source without installing, updating or deploying any files.
use super::{central_repo, library_dir, sync_metadata, RepoLock, SkillRecord, SkillStore};
use crate::core::{content_hash::hash_skill_directory_strict, skill_metadata::is_valid_skill_dir};
use anyhow::{bail, ensure, Context, Result};
use rusqlite::{Connection, OpenFlags, TransactionBehavior};
use serde::Serialize;
use std::fs;
use std::path::Path;

#[derive(Debug, Serialize)]
pub struct LocalSourceReport {
    pub skill_id: String,
    pub name: String,
    pub previous_source_type: String,
    pub previous_source_ref: Option<String>,
    pub local_path: String,
    pub recorded_hash: Option<String>,
    pub library_hash: String,
    pub source_hash: String,
    pub content_changed: bool,
    pub recorded_hash_stale: bool,
    pub can_apply: bool,
    pub conflict: Option<String>,
    pub dry_run: bool,
    pub applied: bool,
}

pub fn resolve_skill_reference<'a>(
    skills: &'a [SkillRecord],
    reference: &str,
) -> Result<&'a SkillRecord> {
    let mut matches = skills.iter().filter(|s| {
        s.id == reference
            || s.name == reference
            || s.central_path == reference
            || Path::new(&s.central_path)
                .file_name()
                .and_then(|v| v.to_str())
                == Some(reference)
    });
    let skill = matches
        .next()
        .with_context(|| format!("skill not found: {reference}"))?;
    ensure!(
        matches.next().is_none(),
        "skill reference is ambiguous: {reference}"
    );
    Ok(skill)
}

/// Even a read-only SQLite open can create WAL sidecars in the library.
/// Let SQLite read a private copy, including uncheckpointed commits. Fail
/// closed if a concurrent write or checkpoint races the copy.
fn preview_db(db: &Path, dir: &Path) -> Result<Connection> {
    let wal = db.with_extension("db-wal");
    let stamp = || -> Result<_> {
        let stat = |path: &Path| -> Result<_> {
            let meta = fs::metadata(path)?;
            Ok((meta.len(), meta.modified()?))
        };
        Ok((
            stat(db)?,
            wal.try_exists()?.then(|| stat(&wal)).transpose()?,
        ))
    };
    let before = stamp()?;
    let copy = dir.join("preview.db");
    fs::copy(db, &copy)?;
    if before.1.is_some() {
        fs::copy(&wal, copy.with_extension("db-wal"))?;
    }
    ensure!(
        stamp()? == before,
        "Library changed during preview. Retry the command"
    );
    Ok(Connection::open_with_flags(
        copy,
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?)
}

fn binding_conflict(
    conn: &Connection,
    skills: &[SkillRecord],
    id: &str,
    source: &Path,
) -> Result<Option<String>> {
    for other in skills {
        if other.id == id || !matches!(other.source_type.as_str(), "local" | "import") {
            continue;
        }
        if let Some(path) = &other.source_ref {
            if dunce::canonicalize(path).is_ok_and(|p| p == source) {
                return Ok(Some(format!(
                    "Source already belongs to skill {}",
                    other.id
                )));
            }
        }
    }
    let mut targets = conn.prepare("SELECT target_path FROM skill_targets")?;
    for target in targets.query_map([], |row| row.get::<_, String>(0))? {
        let target = target?;
        let dir = Path::new(&target);
        if crate::core::path_guard::is_path_safe(dir, source)
            || crate::core::path_guard::is_path_safe(source, dir)
        {
            return Ok(Some(format!(
                "Source overlaps a managed deployment: {target}"
            )));
        }
    }
    Ok(None)
}

pub fn set_local_source(reference: &str, path: &Path, dry_run: bool) -> Result<LocalSourceReport> {
    let db = central_repo::db_path();
    ensure!(
        db.is_file(),
        "No existing library database at {}",
        db.display()
    );
    let preview = dry_run.then(tempfile::tempdir).transpose()?;
    let _lock = if dry_run {
        None
    } else {
        Some(RepoLock::acquire_foreground("set local skill source")?)
    };
    // Resolve the reference and check all conflicts under the same lock and
    // database snapshot as the update. Never initialize or migrate this DB.
    let mut conn = match &preview {
        Some(tmp) => preview_db(&db, tmp.path())?,
        None => Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_WRITE)?,
    };
    let tx = conn.transaction_with_behavior(if dry_run {
        TransactionBehavior::Deferred
    } else {
        TransactionBehavior::Immediate
    })?;
    let skills = SkillStore::query_skills_strict(&tx)?;
    let skill = resolve_skill_reference(&skills, reference)?;
    ensure!(
        matches!(
            skill.source_type.as_str(),
            "local" | "import" | "git" | "skillssh"
        ),
        "Unsupported source type: {}",
        skill.source_type
    );
    let library = library_dir(&skill.central_path)?;
    let source = dunce::canonicalize(path)
        .with_context(|| format!("Cannot open source directory {}", path.display()))?;
    let local_path = source.to_str().context("Source path is not valid UTF-8")?;
    ensure!(
        is_valid_skill_dir(&source) && is_valid_skill_dir(&library),
        "Both the source and library directory must contain SKILL.md or skill.md"
    );
    let root = dunce::canonicalize(central_repo::skills_dir())?;
    let real_library = dunce::canonicalize(&library)?;
    ensure!(
        !source.starts_with(&root)
            && !root.starts_with(&source)
            && real_library != root
            && real_library.starts_with(&root)
            && fs::symlink_metadata(&library)?.is_dir(),
        "The source must be independent of the central library"
    );
    let meta = sync_metadata::source_metadata(skill)?;
    let library_hash = hash_skill_directory_strict(&library)?;
    let source_hash = hash_skill_directory_strict(&source)?;
    let content_changed = library_hash != source_hash;
    let recorded_hash_stale = skill.content_hash.as_deref() != Some(&library_hash);
    let mut conflict = binding_conflict(&tx, &skills, &skill.id, &source)?;
    if content_changed && conflict.is_none() {
        conflict =
            Some("Source content differs from the library. Reconcile the files first".into());
    }
    let mut report = LocalSourceReport {
        skill_id: skill.id.clone(),
        name: skill.name.clone(),
        previous_source_type: skill.source_type.clone(),
        previous_source_ref: skill.source_ref.clone(),
        local_path: local_path.to_owned(),
        recorded_hash: skill.content_hash.clone(),
        library_hash,
        source_hash,
        content_changed,
        recorded_hash_stale,
        can_apply: conflict.is_none(),
        conflict,
        dry_run,
        applied: false,
    };
    if dry_run {
        return Ok(report);
    }
    if let Some(reason) = &report.conflict {
        bail!("{reason}");
    }
    if skill.source_type == "local"
        && skill.source_ref.as_deref() == Some(local_path)
        && !recorded_hash_stale
        && skill.last_check_error.is_none()
        && matches!(skill.update_status.as_str(), "local_only" | "up_to_date")
        && skill.source_ref_resolved.is_none()
        && skill.source_subpath.is_none()
        && skill.source_branch.is_none()
        && skill.source_revision.is_none()
        && skill.remote_revision.is_none()
    {
        return Ok(report);
    }
    // The repo lock serializes the app, but not edits made in an external editor.
    ensure!(
        hash_skill_directory_strict(&library)? == report.library_hash
            && hash_skill_directory_strict(&source)? == report.source_hash,
        "Files changed during comparison. Retry the command"
    );
    ensure!(
        sync_metadata::source_metadata(skill)? == meta,
        "Skill metadata changed during comparison. Retry the command"
    );
    SkillStore::bind_local_source(&tx, &skill.id, local_path, &report.library_hash)?;
    if let Some(previous) = meta {
        let mut next = previous.clone();
        next.source = sync_metadata::SourceMeta {
            source_type: "local".into(),
            ref_: None,
            subpath: None,
            branch: None,
            revision: None,
        };
        if next != previous {
            // The path stays machine-local. Only a type change needs a sync write.
            if let Err(err) = sync_metadata::write_source_metadata(&next)
                .and_then(|_| tx.commit().map_err(Into::into))
            {
                sync_metadata::write_source_metadata(&previous)
                    .with_context(|| format!("{err}. Could not restore source metadata"))?;
                return Err(err);
            }
            report.applied = true;
            return Ok(report);
        }
    }
    tx.commit()?;
    report.applied = true;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::skill_store::{ScenarioRecord, SkillTargetRecord};
    use std::path::PathBuf;

    struct Fixture {
        _guard: std::sync::MutexGuard<'static, ()>,
        _tmp: tempfile::TempDir,
        store: SkillStore,
        source: PathBuf,
        library: PathBuf,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            central_repo::set_test_base_dir_override(None);
        }
    }

    impl Fixture {
        fn new(kind: &str) -> Self {
            let guard = central_repo::test_base_dir_lock();
            let tmp = tempfile::tempdir().unwrap();
            central_repo::set_test_base_dir_override(Some(tmp.path().join("repo")));
            let library = central_repo::skills_dir().join("custom");
            let source = tmp.path().join("new source");
            for dir in [&library, &source] {
                fs::create_dir_all(dir).unwrap();
                fs::write(dir.join("SKILL.md"), "---\nname: example\n---\n").unwrap();
            }
            let store = SkillStore::new(&central_repo::db_path()).unwrap();
            let mut row = super::super::tests::sample_skill("id", "custom", &library);
            row.source_type = kind.into();
            row.update_status = "source_missing".into();
            row.last_check_error = Some("old error".into());
            row.source_ref = Some(tmp.path().join("gone").to_string_lossy().into_owned());
            row.content_hash = Some("stale".into());
            if matches!(kind, "git" | "skillssh") {
                row.source_ref = Some("example/repo".into());
                row.source_ref_resolved = Some("https://example.org/repo.git".into());
                row.source_branch = Some("main".into());
                row.source_subpath = Some("skills/example".into());
                row.source_revision = Some("aaa".into());
                row.remote_revision = Some("bbb".into());
            }
            store.insert_skill(&row).unwrap();
            sync_metadata::write_all_from_db(&store).unwrap();
            Self {
                _guard: guard,
                _tmp: tmp,
                store,
                source,
                library,
            }
        }

        fn row(&self) -> SkillRecord {
            self.store.get_skill_by_id("id").unwrap().unwrap()
        }
    }

    #[test]
    fn git_to_local_keeps_files_relationships_and_local_only_path_across_reindex() {
        let f = Fixture::new("git");
        let target = f._tmp.path().join("copy");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("SKILL.md"), "agent edit").unwrap();
        fs::write(f.library.join(".gitignore"), "private").unwrap();
        f.store
            .insert_target(&SkillTargetRecord {
                id: "deployment".into(),
                skill_id: "id".into(),
                tool: "cursor".into(),
                target_path: target.to_string_lossy().into_owned(),
                mode: "copy".into(),
                status: "ok".into(),
                synced_at: Some(1),
                last_error: None,
                source_hash: None,
            })
            .unwrap();
        let conflict = set_local_source("id", &target, true).unwrap();
        assert!(conflict.conflict.unwrap().contains("deployment"));
        assert!(set_local_source("id", &target, false).is_err());
        f.store.set_tags_for_skill("id", &["tag".into()]).unwrap();
        f.store
            .insert_scenario(&ScenarioRecord {
                id: "preset".into(),
                name: "Preset".into(),
                description: None,
                icon: None,
                sort_order: 0,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        f.store.add_skill_to_scenario("preset", "id").unwrap();
        sync_metadata::write_all_from_db(&f.store).unwrap();
        let report = set_local_source("id", &f.source, false).unwrap();
        assert!(report.applied && report.recorded_hash_stale);
        let row = f.row();
        assert_eq!(row.source_type, "local");
        assert_eq!(row.update_status, "local_only");
        assert_eq!(row.content_hash.as_ref(), Some(&report.library_hash));
        assert!(
            row.source_ref_resolved.is_none()
                && row.source_branch.is_none()
                && row.source_subpath.is_none()
                && row.source_revision.is_none()
                && row.remote_revision.is_none()
                && row.last_check_error.is_none()
        );
        let metadata = sync_metadata::source_metadata(&row).unwrap().unwrap();
        assert!(metadata.source.ref_.is_none());
        assert!(metadata.source.revision.is_none());
        sync_metadata::reindex_from_metadata(&f.store).unwrap();
        let after = f.row();
        assert_eq!(
            after.source_ref.as_deref(),
            Some(report.local_path.as_str())
        );
        assert_eq!(after.source_type, "local");
        assert!(after.source_revision.is_none());
        assert_eq!(after.name, "custom");
        assert_eq!(after.central_path, row.central_path);
        assert_eq!(f.store.get_all_skills().unwrap().len(), 1);
        assert_eq!(f.store.get_tags_map().unwrap()["id"], ["tag"]);
        assert_eq!(
            f.store.get_skill_ids_for_scenario("preset").unwrap(),
            ["id"]
        );
        assert_eq!(
            f.store.get_targets_for_skill("id").unwrap()[0].id,
            "deployment"
        );
        assert_eq!(
            fs::read_to_string(target.join("SKILL.md")).unwrap(),
            "agent edit"
        );
        assert_eq!(
            fs::read_to_string(f.library.join(".gitignore")).unwrap(),
            "private"
        );
        assert!(
            !set_local_source("custom", &f.source, false)
                .unwrap()
                .applied
        );
        assert_eq!(f.row().updated_at, after.updated_at);
        let fresh = SkillStore::new(&f._tmp.path().join("fresh.db")).unwrap();
        sync_metadata::reindex_from_metadata(&fresh).unwrap();
        assert!(fresh
            .get_skill_by_id("id")
            .unwrap()
            .unwrap()
            .source_ref
            .is_none());
    }

    #[test]
    fn preview_reads_live_wal_and_rejects_library_edits_even_if_record_matches_source() {
        let f = Fixture::new("local");
        let mut row = f.row();
        row.content_hash = Some(hash_skill_directory_strict(&f.source).unwrap());
        f.store.upsert_skill(&row).unwrap();
        fs::write(f.library.join("SKILL.md"), "library edit").unwrap();
        let preview = set_local_source("id", &f.source, true).unwrap();
        assert!(preview.content_changed && !preview.can_apply && !preview.applied);
        assert_eq!(preview.recorded_hash.as_ref(), Some(&preview.source_hash));
        assert!(preview.conflict.is_some());
        assert!(set_local_source("id", &f.source, false).is_err());
        assert_eq!(
            serde_json::to_value(f.row()).unwrap(),
            serde_json::to_value(row).unwrap()
        );
        assert_eq!(
            fs::read_to_string(f.library.join("SKILL.md")).unwrap(),
            "library edit"
        );
    }

    #[test]
    fn refuses_a_changed_sync_snapshot_without_overwriting_it() {
        let f = Fixture::new("git");
        let original = f.row();
        let mut meta = sync_metadata::source_metadata(&original).unwrap().unwrap();
        meta.source.branch = Some("other".into());
        sync_metadata::write_source_metadata(&meta).unwrap();
        assert!(set_local_source("id", &f.source, true).is_err());
        assert!(set_local_source("id", &f.source, false).is_err());
        assert_eq!(f.row().source_ref, original.source_ref);
        let bytes = fs::read(sync_metadata::metadata_dir().join("skills/id.json")).unwrap();
        assert_eq!(
            serde_json::from_slice::<sync_metadata::SkillMetaFile>(&bytes).unwrap(),
            meta
        );
    }

    #[test]
    fn accepts_missing_old_paths_and_rejects_invalid_and_duplicate_sources() {
        for kind in ["local", "import", "skillssh"] {
            let f = Fixture::new(kind);
            assert!(set_local_source("id", &f.library, false).is_err());
            assert!(set_local_source("id", f._tmp.path(), false).is_err());
            assert!(set_local_source("id", &f.source.join("missing"), false).is_err());
            let original = f.row();
            let preview = set_local_source("id", &f.source, true).unwrap();
            assert!(preview.can_apply && !preview.applied && preview.recorded_hash_stale);
            assert_eq!(original.source_ref, f.row().source_ref);
            assert!(set_local_source("id", &f.source, false).unwrap().applied);
            let mut other = f.row();
            other.id = "second".into();
            other.central_path.push_str("-2");
            other.source_ref = Some(f.source.join(".").to_string_lossy().into_owned());
            f.store.insert_skill(&other).unwrap();
            assert!(!set_local_source("id", &f.source, true).unwrap().can_apply);
            assert!(set_local_source("id", &f.source, false).is_err());
            assert!(set_local_source("custom", &f.source, true).is_err());
        }
    }
}
