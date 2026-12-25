//! Evidence published by the host train under root custody, independently of
//! lifecycle signatures and of the currently selected package.
use orkestr_v2_contracts::capability::registry::*;
use orkestr_v2_store_sqlite::{capability_registry::CapabilityIssuers, ResourceError};
use rustix::fs::{flock, open, openat, FlockOperation, Mode, OFlags as F};
use rustix::io::Errno;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::Read,
    os::unix::fs::MetadataExt,
    path::{Component, Path},
};

const LIMIT: u64 = 256 * 1024;
const MISMATCH: ResourceError = ResourceError::Conflict("capability_evidence_mismatch");

pub(super) struct Records {
    directory: File,
    custodian: u32,
}

pub(super) fn host_records() -> Result<Records, ResourceError> {
    let path = Path::new("/etc/orkestr/capability-governance");
    let flags = F::RDONLY | F::CLOEXEC | F::NOFOLLOW | F::DIRECTORY;
    let mut directory =
        File::from(open("/", flags, Mode::empty()).map_err(|_| ResourceError::Unauthorized)?);
    trusted(&directory, 0, true)?;
    for part in path.components().skip(1) {
        let Component::Normal(part) = part else {
            return Err(MISMATCH);
        };
        directory = File::from(
            openat(&directory, part, flags, Mode::empty())
                .map_err(|_| ResourceError::Unauthorized)?,
        );
        trusted(&directory, 0, true)?;
    }
    Ok(Records {
        directory,
        custodian: 0,
    })
}

fn trusted(file: &File, uid: u32, directory: bool) -> Result<(), ResourceError> {
    let metadata = file.metadata().map_err(|_| MISMATCH)?;
    if metadata.uid() != uid
        || metadata.mode() & 0o022 != 0
        || if directory {
            !metadata.is_dir()
        } else {
            !metadata.is_file() || metadata.nlink() != 1
        }
    {
        return Err(MISMATCH);
    }
    Ok(())
}

#[derive(Deserialize)]
struct AcceptedReleases {
    current: AcceptedLock,
    previous: AcceptedLock,
}

#[derive(Deserialize)]
struct AcceptedLock {
    lock_sha256: EvidenceDigest,
    packages: Vec<LockedPackage>,
}

#[derive(Deserialize)]
struct LockedPackage {
    sha256: EvidenceDigest,
    source_sha: SourceCommit,
    payload_sha256: Option<EvidenceDigest>,
    #[cfg(target_os = "linux")]
    #[serde(default)]
    schema_sha256: std::collections::BTreeMap<String, EvidenceDigest>,
}

impl AcceptedLock {
    fn contains(&self, evidence: &PackageEvidence) -> bool {
        self.packages.iter().any(|package| {
            package.sha256 == evidence.package_sha256
                && package.source_sha == evidence.source_commit
        })
    }

    fn verifies(&self, evidence: &PackageEvidence) -> bool {
        self.lock_sha256 == evidence.release_lock_sha256 && self.contains(evidence)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RetirementRecord {
    owner: orkestr_v2_contracts::OwnerId,
    id: orkestr_v2_contracts::capability::CapabilityId,
    audit_sequence: i64,
    package: PackageEvidence,
    archive: Option<StateArchiveEvidence>,
    registration_release_sha256: EvidenceDigest,
}

#[cfg(all(test, target_os = "linux"))]
pub(super) fn dispatch_fixture(directory: &Path) -> Records {
    Records {
        directory: File::open(directory).unwrap(),
        custodian: rustix::process::geteuid().as_raw(),
    }
}

impl Records {
    fn open_optional(&self, name: &str) -> Result<Option<File>, ResourceError> {
        let flags = F::RDONLY | F::CLOEXEC | F::NOFOLLOW | F::NONBLOCK;
        let file = match openat(&self.directory, name, flags, Mode::empty()) {
            Ok(file) => File::from(file),
            Err(Errno::NOENT) => return Ok(None),
            Err(_) => return Err(MISMATCH),
        };
        trusted(&file, self.custodian, false)?;
        Ok(Some(file))
    }

    fn open(&self, name: &str) -> Result<File, ResourceError> {
        self.open_optional(name)?.ok_or(MISMATCH)
    }

    fn read(&self, name: &str) -> Result<String, ResourceError> {
        Self::read_file(self.open(name)?)
    }

    fn read_file(file: File) -> Result<String, ResourceError> {
        let mut data = String::new();
        file.take(LIMIT + 1)
            .read_to_string(&mut data)
            .map_err(|_| MISMATCH)?;
        if data.len() as u64 > LIMIT {
            return Err(MISMATCH);
        }
        Ok(data)
    }

    pub(super) fn issuers(&self) -> Result<CapabilityIssuers, ResourceError> {
        CapabilityIssuers::from_config(
            &self
                .read("issuers.json")
                .map_err(|_| ResourceError::Unauthorized)?,
        )
        .map_err(|_| ResourceError::Unauthorized)
    }

    pub(super) fn guard_issuer_epoch(
        &self,
        issuers: &CapabilityIssuers,
    ) -> Result<File, ResourceError> {
        // The protected publisher takes LOCK_EX on this same inode before
        // replacing issuers.json. Never wait for it with a SQLite writer open.
        let guard = self.open(".issuer-update.lock")?;
        flock(&guard, FlockOperation::NonBlockingLockShared)
            .map_err(|_| ResourceError::Unavailable)?;
        if &self.issuers()? != issuers {
            return Err(ResourceError::Unauthorized);
        }
        Ok(guard)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn dispatch_policy(&self) -> Result<(super::dispatch::Policy, File), ResourceError> {
        // The Root policy and accepted-release publisher take the exclusive
        // lock before replacement. The broker cannot publish policy.
        let guard = self.open(".dispatch-update.lock")?;
        flock(&guard, FlockOperation::NonBlockingLockShared)
            .map_err(|_| ResourceError::Unavailable)?;
        Ok((
            super::dispatch::Policy::from_json(&self.read("dispatch-brokers.json")?)?,
            guard,
        ))
    }

    #[cfg(target_os = "linux")]
    pub(super) fn verify_dispatch_package(
        &self,
        call: &orkestr_v2_store_sqlite::capability_registry::dispatch::DispatchStart,
    ) -> Result<(), ResourceError> {
        let evidence = &call.package;
        let lock = self.admission_lock()?;
        if lock.lock_sha256 != evidence.release_lock_sha256
            || !lock.packages.iter().any(|package| {
                package.sha256 == evidence.package_sha256
                    && package.source_sha == evidence.source_commit
                    && package.payload_sha256.as_ref() == Some(&call.snapshot_sha256)
                    && match (&call.schema, &call.schema_sha256) {
                        (None, None) => true,
                        (Some(path), Some(hash)) => {
                            package.schema_sha256.get(path.as_str()) == Some(hash)
                        }
                        _ => false,
                    }
            })
        {
            return Err(MISMATCH);
        }
        Ok(())
    }

    fn accepted_releases(&self) -> Result<AcceptedReleases, ResourceError> {
        serde_json::from_str(&self.read("accepted-releases.json")?).map_err(|_| MISMATCH)
    }

    fn admission_lock(&self) -> Result<AcceptedLock, ResourceError> {
        let accepted = self.accepted_releases()?.current;
        let Some(file) = self.open_optional("qualifying-releases.json")? else {
            return Ok(accepted);
        };
        let pending: AcceptedReleases =
            serde_json::from_str(&Self::read_file(file)?).map_err(|_| MISMATCH)?;
        if pending.previous.lock_sha256 != accepted.lock_sha256
            && pending.current.lock_sha256 != accepted.lock_sha256
        {
            return Err(MISMATCH);
        }
        Ok(pending.current)
    }

    pub(super) fn verify(
        &self,
        request: &CapabilityTrainAction,
        replacing: Option<&PackageEvidence>,
    ) -> Result<(), ResourceError> {
        match &request.action {
            LifecycleAction::Install { evidence } => {
                if !self.admission_lock()?.verifies(evidence) {
                    return Err(MISMATCH);
                }
            }
            LifecycleAction::Rollback { evidence } => {
                let releases = self.accepted_releases()?;
                if releases.current.lock_sha256 != evidence.replacing_lock_sha256
                    || !releases.current.contains(replacing.ok_or(MISMATCH)?)
                    || !releases.previous.verifies(&evidence.restored_package)
                {
                    return Err(MISMATCH);
                }
            }
            LifecycleAction::Retire { evidence } => {
                let name = retirement_record_name(request);
                let record: RetirementRecord =
                    serde_json::from_str(&self.read(&name)?).map_err(|_| MISMATCH)?;
                if record.owner != request.owner
                    || record.id != request.id
                    || record.audit_sequence != request.expected_audit_sequence
                    || record.package != evidence.package
                    || record.package.version != request.version
                    || record.archive != evidence.archive
                    || record.registration_release_sha256 != evidence.registration_release_sha256
                {
                    return Err(MISMATCH);
                }
            }
            _ => {}
        }
        Ok(())
    }
}

fn retirement_record_name(request: &CapabilityTrainAction) -> String {
    let target = format!(
        "{}\n{}\n{}",
        request.owner,
        request.id.as_str(),
        request.version.as_str()
    );
    format!("retirement-{:x}.json", Sha256::digest(target))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{fs, os::unix::fs::PermissionsExt, path::PathBuf};

    struct Fixture(PathBuf, Records);

    impl Fixture {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("capability-records-{}", uuid::Uuid::new_v4()));
            fs::create_dir(&path).unwrap();
            let directory = File::open(&path).unwrap();
            let custodian = directory.metadata().unwrap().uid();
            let fixture = Self(
                path,
                Records {
                    directory,
                    custodian,
                },
            );
            File::create(fixture.0.join(".issuer-update.lock"))
                .unwrap()
                .set_permissions(fs::Permissions::from_mode(0o644))
                .unwrap();
            fixture.write(
                "issuers.json",
                json!({
                    "revision": 1,
                    "audience": "fixture",
                    "repository": "fixture/product",
                    "train": "1".repeat(64),
                    "independent": "2".repeat(64),
                    "coordinator": "3".repeat(64),
                    "owner": "4".repeat(64),
                    "revoked_key_ids": []
                }),
            );
            fixture
        }

        fn write(&self, name: &str, data: serde_json::Value) {
            let file = self.0.join(name);
            fs::write(&file, data.to_string()).unwrap();
            fs::set_permissions(file, fs::Permissions::from_mode(0o600)).unwrap();
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn digest(c: char) -> EvidenceDigest {
        c.to_string().repeat(64).try_into().unwrap()
    }

    fn package(version: &str, lock: char, hash: char) -> PackageEvidence {
        serde_json::from_value(json!({
            "version": version,
            "manifest_sha256": digest('0'),
            "source_commit": "a".repeat(40),
            "package_sha256": digest(hash),
            "release_lock_sha256": digest(lock)
        }))
        .unwrap()
    }

    fn request(version: &str, action: LifecycleAction) -> CapabilityTrainAction {
        serde_json::from_value(json!({
            "audience": "fixture",
            "issuer_policy_revision": 1,
            "owner": "00000000-0000-4000-8000-000000000001",
            "id": "example.watcher",
            "version": version,
            "expected_audit_sequence": 23,
            "expires_at_ms": 1,
            "action": action,
        }))
        .unwrap()
    }

    #[test]
    fn issuer_epoch_and_publication_use_the_same_lock() {
        let fixture = Fixture::new();
        let issuers = fixture.1.issuers().unwrap();
        let publisher_guard = fixture.1.open(".issuer-update.lock").unwrap();
        let core_guard = fixture.1.guard_issuer_epoch(&issuers).unwrap();
        assert_eq!(
            flock(&publisher_guard, FlockOperation::NonBlockingLockExclusive),
            Err(rustix::io::Errno::WOULDBLOCK)
        );
        drop(core_guard);
        flock(&publisher_guard, FlockOperation::NonBlockingLockExclusive).unwrap();
        assert!(matches!(
            fixture.1.guard_issuer_epoch(&issuers),
            Err(ResourceError::Unavailable)
        ));
        let mut rotated: serde_json::Value =
            serde_json::from_str(&fixture.1.read("issuers.json").unwrap()).unwrap();
        rotated["revision"] = json!(2);
        rotated["revoked_key_ids"] = json!([digest('c')]);
        fixture.write("new-issuers.json", rotated);
        fs::rename(
            fixture.0.join("new-issuers.json"),
            fixture.0.join("issuers.json"),
        )
        .unwrap();
        drop(publisher_guard);
        assert!(matches!(
            fixture.1.guard_issuer_epoch(&issuers),
            Err(ResourceError::Unauthorized)
        ));
        assert!(fixture
            .1
            .guard_issuer_epoch(&fixture.1.issuers().unwrap())
            .is_ok());
    }

    #[test]
    fn qualifying_pair_supplies_install_evidence_without_advancing_acceptance() {
        let fixture = Fixture::new();
        let prior = package("1.0.0", 'b', '1');
        let candidate = package("2.0.0", 'c', '2');
        let lock = |package: &PackageEvidence| {
            json!({"lock_sha256": package.release_lock_sha256, "packages": [
                {"sha256": package.package_sha256, "source_sha": package.source_commit}
            ]})
        };
        fixture.write(
            "accepted-releases.json",
            json!({"current": lock(&prior), "previous": lock(&prior)}),
        );
        let install = request(
            "2.0.0",
            LifecycleAction::Install {
                evidence: candidate.clone(),
            },
        );
        assert!(fixture.1.verify(&install, None).is_err());
        fixture.write(
            "qualifying-releases.json",
            json!({"current": lock(&candidate), "previous": lock(&prior)}),
        );
        assert!(fixture.1.verify(&install, None).is_ok());
        assert_eq!(
            fixture.1.accepted_releases().unwrap().current.lock_sha256,
            prior.release_lock_sha256
        );
        fixture.write(
            "qualifying-releases.json",
            json!({"current": lock(&candidate), "previous": lock(&candidate)}),
        );
        assert!(fixture.1.verify(&install, None).is_err());
    }

    #[test]
    fn rollback_binds_to_previous_acceptance_and_checks_both_package_memberships() {
        let fixture = Fixture::new();
        let prior = package("1.0.0", 'b', '1');
        let replacing = package("2.0.0", 'c', '2');
        fixture.write(
            "accepted-releases.json",
            json!({
                "current": {"lock_sha256": digest('c'), "packages": [
                    {"sha256": replacing.package_sha256, "source_sha": replacing.source_commit}
                ]},
                "previous": {"lock_sha256": digest('b'), "packages": [
                    {"sha256": prior.package_sha256, "source_sha": prior.source_commit}
                ]}
            }),
        );
        let evidence = PackageRollbackEvidence {
            replacing_lock_sha256: digest('c'),
            restored_package: prior,
            restored_state: None,
            healthy_at_ms: None,
        };
        let request_for = |evidence| request("1.0.0", LifecycleAction::Rollback { evidence });
        assert!(fixture
            .1
            .verify(&request_for(evidence.clone()), Some(&replacing))
            .is_ok());
        let mut wrong = evidence.clone();
        wrong.restored_package.release_lock_sha256 = digest('a');
        assert!(fixture
            .1
            .verify(&request_for(wrong), Some(&replacing))
            .is_err());
        let mut wrong = evidence.clone();
        wrong.restored_package.package_sha256 = digest('3');
        assert!(fixture
            .1
            .verify(&request_for(wrong), Some(&replacing))
            .is_err());
        let mut wrong = evidence.clone();
        wrong.replacing_lock_sha256 = digest('d');
        assert!(fixture
            .1
            .verify(&request_for(wrong), Some(&replacing))
            .is_err());
        assert!(fixture
            .1
            .verify(&request_for(evidence), Some(&package("2.0.0", 'c', '3')))
            .is_err());
        let install = request(
            "2.0.0",
            LifecycleAction::Install {
                evidence: replacing,
            },
        );
        assert!(fixture.1.verify(&install, None).is_ok());
    }

    #[test]
    fn retirement_requires_exact_custody_archive_restore_and_registration_digests() {
        let fixture = Fixture::new();
        let evidence = RetirementEvidence {
            package: package("1.0.0", 'b', '1'),
            archive: Some(StateArchiveEvidence {
                archive_sha256: digest('a'),
                verified_restore_sha256: digest('f'),
            }),
            registration_release_sha256: digest('7'),
            owner_approval: None,
        };
        let request_for = |evidence| request("1.0.0", LifecycleAction::Retire { evidence });
        let retirement = request_for(evidence.clone());
        let name = retirement_record_name(&retirement);
        assert!(fixture.1.verify(&retirement, None).is_err());
        fixture.write(
            &name,
            json!({
                "owner": retirement.owner,
                "id": retirement.id,
                "audit_sequence": retirement.expected_audit_sequence,
                "package": evidence.package,
                "archive": evidence.archive,
                "registration_release_sha256": evidence.registration_release_sha256
            }),
        );
        assert!(fixture.1.verify(&retirement, None).is_ok());
        let mut wrong = evidence.clone();
        wrong.archive.as_mut().unwrap().archive_sha256 = digest('b');
        assert!(fixture.1.verify(&request_for(wrong), None).is_err());
        let mut wrong = evidence.clone();
        wrong.archive.as_mut().unwrap().verified_restore_sha256 = digest('b');
        assert!(fixture.1.verify(&request_for(wrong), None).is_err());
        let mut wrong = evidence;
        wrong.registration_release_sha256 = digest('b');
        assert!(fixture.1.verify(&request_for(wrong), None).is_err());
        let mut stale = retirement;
        stale.expected_audit_sequence += 1;
        assert!(fixture.1.verify(&stale, None).is_err());
    }
}
