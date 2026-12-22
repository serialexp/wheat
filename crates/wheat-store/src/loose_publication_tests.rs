use super::*;
use crate::publication_fault::capture;
use wheat_core::DirectoryNode;

#[test]
fn loose_metadata_returned_error_matrix() {
    let run = |fail_at| {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let moved = temp.path().join("displaced");
        fs::create_dir(&root).unwrap();
        let held = Arc::new(PrivateDirectory::open(&root, false).unwrap());
        let loose = LooseObjectStore::with_held_parent(
            root.join("objects"),
            held,
            OsStr::new("objects"),
            Durability::Durable,
        );
        fs::rename(&root, &moved).unwrap();
        fs::create_dir_all(root.join("objects")).unwrap();
        fs::write(root.join("objects/foreign"), b"preserve").unwrap();
        let bytes = DirectoryNode::default().canonical_bytes();
        let id = ObjectId::of_canonical_bytes(&bytes);
        let (result, sites) = capture(fail_at, || futures::executor::block_on(loose.put(&bytes)));
        if fail_at.is_none() {
            assert_eq!(result.unwrap(), id);
        }
        futures::executor::block_on(loose.put(&bytes)).unwrap();
        assert_eq!(loose.list_ids().unwrap(), vec![id]);
        assert_eq!(loose.read_verified(id).unwrap().canonical_bytes, bytes);
        assert!(!loose.path(id).exists());
        assert_eq!(fs::read(root.join("objects/foreign")).unwrap(), b"preserve");
        sites
    };
    let sites = run(None);
    eprintln!(
        "loose metadata publication boundaries ({}): {sites:?}",
        sites.len()
    );
    for (ordinal, site) in sites.into_iter().enumerate() {
        assert_eq!(run(Some(ordinal))[ordinal], site);
    }
}
