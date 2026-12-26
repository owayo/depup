//! Cargo.lock の監査と、差し戻しが時間切れになったときの再実行。
use super::*;
use crate::cargo_scope::CargoAnchor;
use crate::domain::{ManifestUpdateResult, UpdateResult};
use crate::install::{RustLockPlan, scoped::cargo_scope_from_lock};
use crate::manifest::{CargoTomlParser, ManifestParser, split_utf8_bom};

impl InstallTransactions {
    fn cargo_task_index(&self, lock: &Path) -> Option<usize> {
        self.tasks
            .iter()
            .position(|task| task.rust_root.is_some() && task.managed.contains(lock))
    }

    /// Windows で名前だけを渡すと PATH より depup.exe の隣の cargo.exe が優先される。
    /// install がなかった lock だけは、ここで install と同じ方法で解決する (#330)。
    pub(in crate::install) fn cargo_anchor(&self, directory: &Path) -> CargoAnchor {
        let lock = identity(&directory.join("Cargo.lock"));
        let command = self
            .cargo_task_index(&lock)
            .and_then(|index| self.tasks[index].command.as_ref().ok()?.as_ref());
        CargoAnchor {
            cwd: directory.to_path_buf(),
            program: command.map_or_else(
                || crate::package_manager::resolve_program("cargo", directory),
                |command| command.program.clone(),
            ),
        }
    }

    /// 最初の install と同じ単位・実行ファイルを使う。復元先は最初の実行前のまま保つ。
    pub(in crate::install) fn retry_cargo(
        &mut self,
        lock: &RustLockPlan,
        summary: &UpdateSummary,
        excluded: &BTreeSet<String>,
        runner: &mut impl FnMut(&PreparedInstall) -> InstallResult,
    ) -> Result<bool, String> {
        let path = identity(&lock.directory.join("Cargo.lock"));
        let Some(index) = self.cargo_task_index(&path) else {
            return Ok(false);
        };
        let unit = self.task_units[index];
        // Tauri など、別のジョブと一緒に更新・復元する単位は分割しない。
        if self.units[unit].failure.is_some()
            || self.task_units.iter().filter(|&&id| id == unit).count() != 1
        {
            return Ok(false);
        }
        let task = &self.tasks[index];
        let Some(mut command) = task.command.clone()? else {
            return Ok(false);
        };
        let Some(original) = &self.files[&path].before.bytes else {
            return Ok(false);
        };
        let mut writes = BTreeMap::from([(path, original.clone())]);
        let mut retained = Vec::new();
        for &i in &task.summaries {
            let manifest = &summary.manifests[i];
            if !manifest.has_updates() {
                continue;
            }
            if manifest
                .updates()
                .any(|item| item.dependency().git_source.is_some())
            {
                return Ok(false);
            }
            let mut keep = manifest.clone();
            keep.results.retain(|item| {
                item.is_update()
                    && item.write_error().is_none()
                    && !excluded.contains(item.package_name())
            });
            if keep.update_count() != manifest.update_count() {
                let key = identity(&manifest.path);
                if !task.files.contains(&key) || writes.contains_key(&key) {
                    return Ok(false);
                }
                let record = &self.files[&key];
                // 同じ書き換えを再現できる場合だけ、元の宣言から残す版を組み直す。
                if Some(&render(record, manifest)?) != record.expected.bytes.as_ref() {
                    return Ok(false);
                }
                writes.insert(key, render(record, &keep)?);
            }
            if keep.has_updates() {
                retained.push(keep);
            }
        }
        if retained.is_empty() || writes.len() == 1 {
            return Ok(false);
        }
        let content = std::str::from_utf8(original).map_err(|error| error.to_string())?;
        let scope = cargo_scope_from_lock(content, &retained.iter().collect::<Vec<_>>())?;
        command.argv =
            SystemPackageManager::new().scoped_install_args("cargo", &lock.policy, &scope)?;

        // 1 ファイルでも変わっていれば全体に手を付けず、通常の復元処理へ戻す。
        for key in &task.files {
            let record = &self.files[key];
            let current = read_record(record).map_err(|error| error.to_string())?;
            if record.conflict.is_some() || !record.expected.matches(&current) {
                return Err("project files changed before the Cargo retry".into());
            }
        }
        for (key, bytes) in writes {
            let record = self.files.get_mut(&key).unwrap();
            if record.expected.bytes.as_ref() != Some(&bytes) {
                write_checked(
                    &record.guards[0],
                    &record.expected,
                    &bytes,
                    record.before.permissions.as_ref(),
                )
                .map_err(|error| error.to_string())?;
                record.expected.bytes = Some(bytes);
                record.expected.permissions = record.before.permissions.clone();
            }
        }
        Ok(self.run_step(index, &command, runner))
    }
}

fn render(record: &FileRecord, manifest: &ManifestUpdateResult) -> Result<Vec<u8>, String> {
    let before = record
        .before
        .bytes
        .as_deref()
        .ok_or("missing pre-install Cargo.toml")?;
    let (bom, body) =
        split_utf8_bom(std::str::from_utf8(before).map_err(|error| error.to_string())?);
    let mut content = body.to_string();
    for item in manifest.updates() {
        if let UpdateResult::Update {
            dependency,
            new_version,
            ..
        } = item
        {
            content = CargoTomlParser
                .update_version(&content, dependency.manifest_name(), new_version)
                .map_err(|error| error.to_string())?;
        }
    }
    Ok(format!("{bom}{content}").into_bytes())
}
