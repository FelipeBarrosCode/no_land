use super::*;
use crate::{backup::run_backup, AgentConfig};
use noland_restore::{prepare_restore, restore_pipelined, PipelineOptions};
use noland_storage::{
    execute_full_deletion, prepare_full_deletion_selected, read_committed_manifest,
    read_pack_index, LocalStorage,
};
use uuid::Uuid;

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        Self(crate::index_test_support::root("hosted-dolphin"))
    }

    fn agent(&self, directory: &str, docker: bool) -> StateAgent {
        let mut config = AgentConfig::isolated(self.0.join(directory));
        fs::create_dir_all(&config.home).unwrap();
        if docker {
            config.docker_session = Some(LogicalSessionPaths {
                home: config.home.clone(),
                config: config.home.join("settings"),
                data: config.home.join("user-data"),
                cache: config.home.join("caches"),
            });
        }
        StateAgent::boot(config).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write(path: &Path, bytes: impl AsRef<[u8]>) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

fn image(version: u8) -> (String, Vec<u8>) {
    let mut bytes = vec![version; 8192];
    bytes[..6].copy_from_slice(b"\x7fELF\x02\x01");
    bytes[8..11].copy_from_slice(b"AI\x02");
    bytes[18..20].copy_from_slice(&elf_machine().unwrap().to_le_bytes());
    (blake3::hash(&bytes).to_hex().to_string(), bytes)
}

fn install_title(agent: &StateAgent, id: &str, name: &str, build: &str) -> AppId {
    let root = base(agent).unwrap().join("titles").join(id);
    write(
        &root.join(REGISTRATION),
        serde_json::to_vec(&Registration {
            name: name.into(),
            build: build.into(),
        })
        .unwrap(),
    );
    let mut disc = [0; 64];
    disc[..6].copy_from_slice(id.as_bytes());
    disc[24..28].copy_from_slice(&[0x5d, 0x1c, 0x9e, 0xa3]);
    write(&root.join(DISC), disc);
    write(&root.join(save_path(id)).join("save.bin"), name.as_bytes());
    write(&root.join("user/Wii/shared2/account.dat"), b"unrelated");
    AppId(title_key(id))
}

async fn backup(
    agent: &StateAgent,
    app: &AppId,
    storage: &LocalStorage,
    master: &MasterKey,
    mode: BackupMode,
) -> Result<BundleManifest> {
    run_backup(
        agent,
        app,
        mode,
        BackupPerformanceMode::Automatic,
        storage,
        master,
        None,
    )
    .await
}

#[tokio::test]
async fn hosted_titles_share_pinned_parent_and_restore_after_sibling_deletion() {
    let fixture = Fixture::new();
    let source = fixture.agent("source", true);
    let destination = fixture.agent("destination", false);
    let storage = LocalStorage::new(fixture.0.join("storage"));
    let master = MasterKey::generate();
    let (build, bytes) = image(1);
    let first = install_title(&source, "RABA01", "First title", &build);
    let second = install_title(&source, "RABB01", "Second title", &build);
    let installed = Title::load(&source, &first).unwrap();
    write(&installed.runner(), &bytes);
    source.discover().unwrap();
    assert!(source.db.get_app(&first).unwrap().is_some());
    assert!(source.db.get_app(&second).unwrap().is_some());

    let first_bundle = backup(
        &source,
        &first,
        &storage,
        &master,
        BackupMode::CompleteApplication,
    )
    .await
    .unwrap();
    let second_bundle = backup(
        &source,
        &second,
        &storage,
        &master,
        BackupMode::PersonalState,
    )
    .await
    .unwrap();
    assert_eq!(first_bundle.files.len(), 4);
    assert_eq!(second_bundle.files.len(), 3);
    assert!(!second_bundle
        .files
        .iter()
        .any(|file| file.relative_path == DISC));
    let parent = first_bundle
        .files
        .iter()
        .find(|file| first_bundle.is_hosted_parent_file(file))
        .unwrap();
    let chunk = &parent.chunks[0].hash;
    let first_index = read_pack_index(&storage, &master, &first, first_bundle.bundle_id)
        .await
        .unwrap();
    let second_index = read_pack_index(&storage, &master, &second, second_bundle.bundle_id)
        .await
        .unwrap();
    let parent_pack = &first_index
        .iter()
        .find(|entry| &entry.chunk_hash == chunk)
        .unwrap()
        .pack_id;
    assert_eq!(
        &second_index
            .iter()
            .find(|entry| &entry.chunk_hash == chunk)
            .unwrap()
            .pack_id,
        parent_pack,
    );

    let plan = prepare_full_deletion_selected(
        &storage,
        &master,
        &[(second, second_bundle.bundle_id)],
        Uuid::new_v4(),
        &crate::repository::owner(&source, &master).unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(plan.targets.len(), 1);
    assert!(plan.retains_hosted_parent_packs);
    assert!(!plan.packs.contains_key(parent_pack));
    let guard = crate::repository::acquire(&source, &storage, &master, plan.operation_id)
        .await
        .unwrap();
    guard
        .finish(execute_full_deletion(&storage, &master, &plan).await)
        .await
        .unwrap();

    // A newer local installation must neither substitute for the pinned
    // build nor be overwritten on a destination that has no title registered.
    let (new_build, new_image) = image(2);
    let newer = base(&destination)
        .unwrap()
        .join("builds")
        .join(new_build)
        .join(RUNNER);
    write(&newer, &new_image);
    let restore = prepare_restore(
        &storage,
        &master,
        &destination.config.paths,
        &first,
        first_bundle.bundle_id,
        RestoreMode::CompleteApplication,
    )
    .await
    .unwrap()
    .into_shared();
    let roots = restore_roots(&destination, &restore.manifest).unwrap();
    restore_pipelined(
        &storage,
        &master,
        &restore,
        &first_index,
        &roots,
        None,
        None,
        PipelineOptions::default(),
        |_| Ok(()),
    )
    .await
    .unwrap();
    let title = Title::load(&destination, &first).unwrap();
    assert_eq!(title.build(), build);
    assert!(title.launch_ready());
    assert_eq!(fs::read(title.runner()).unwrap(), bytes);
    assert_eq!(fs::read(newer).unwrap(), new_image);
    assert_eq!(
        fs::read(title.save().join("save.bin")).unwrap(),
        b"First title"
    );
    assert!(!title.root().join("user/Wii/shared2/account.dat").exists());
    assert!(Title::load(&destination, &AppId(title_key("RABB01"))).is_err());
}

#[tokio::test]
async fn hosted_backup_fails_closed_when_the_required_parent_is_replaced() {
    let fixture = Fixture::new();
    let source = fixture.agent("source", false);
    let storage = LocalStorage::new(fixture.0.join("storage"));
    let master = MasterKey::generate();
    let (build, bytes) = image(1);
    let app = install_title(&source, "RABA01", "First title", &build);
    let title = Title::load(&source, &app).unwrap();
    write(&title.runner(), &bytes);
    let original = backup(
        &source,
        &app,
        &storage,
        &master,
        BackupMode::CompleteApplication,
    )
    .await
    .unwrap();
    write(&title.runner(), image(2).1);
    assert!(backup(
        &source,
        &app,
        &storage,
        &master,
        BackupMode::CompleteApplication
    )
    .await
    .is_err());
    assert!(
        read_committed_manifest(&storage, &master, &app, original.bundle_id)
            .await
            .is_ok()
    );
    assert_eq!(
        noland_storage::load_catalog(&storage, &master)
            .await
            .unwrap()
            .apps[0]
            .latest_bundle_id,
        original.bundle_id
    );
}
