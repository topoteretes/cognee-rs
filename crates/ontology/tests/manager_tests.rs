#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration test code — panics are acceptable failures"
)]
//! Integration tests for OntologyManager CRUD operations.

use cognee_ontology::{
    OntologyError, OntologyFileInput, OntologyManager, OntologyResolver, OntologyUpload,
    RdfLibOntologyResolver, stored_file_name,
};
use uuid::Uuid;

fn sample_turtle() -> Vec<u8> {
    br#"@prefix owl: <http://www.w3.org/2002/07/owl#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
<http://example.org/Vehicle> a owl:Class ;
    rdfs:label "Vehicle" .
<http://example.org/Car> a owl:Class ;
    rdfs:subClassOf <http://example.org/Vehicle> ;
    rdfs:label "Car" .
"#
    .to_vec()
}

fn upload(key: &str, filename: &str, content: &[u8]) -> OntologyUpload {
    OntologyUpload {
        ontology_key: key.to_string(),
        filename: filename.to_string(),
        content_type: None,
        content: content.to_vec(),
        description: None,
    }
}

#[tokio::test]
async fn upload_and_list() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = OntologyManager::new(dir.path());
    let user = Uuid::new_v4();

    let meta = mgr
        .upload(
            user,
            OntologyUpload {
                description: Some("Vehicle ontology".into()),
                ..upload("vehicles", "vehicles.ttl", &sample_turtle())
            },
        )
        .await
        .unwrap();

    assert_eq!(meta.ontology_key, "vehicles");
    assert_eq!(meta.filename, "vehicles.ttl");
    assert_eq!(meta.size_bytes, sample_turtle().len() as u64);
    assert_eq!(meta.description.as_deref(), Some("Vehicle ontology"));
    assert_eq!(meta.format.as_deref(), Some("turtle"));

    let list = mgr.list(user).await.unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list["vehicles"], meta);

    // Python's layout: <root>/<user_id>/<blake2s(key)>.owl next to metadata.json.
    let user_dir = dir.path().join(user.to_string());
    assert!(user_dir.join("metadata.json").is_file());
    assert!(
        user_dir
            .join(stored_file_name("vehicles").unwrap())
            .is_file()
    );
}

#[tokio::test]
async fn duplicate_key_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = OntologyManager::new(dir.path());
    let user = Uuid::new_v4();

    mgr.upload(user, upload("dup", "a.ttl", b"a"))
        .await
        .unwrap();
    // The key is trimmed before the duplicate check, as in Python.
    let err = mgr
        .upload(user, upload(" dup ", "b.owl", b"b"))
        .await
        .unwrap_err();
    assert!(matches!(err, OntologyError::DuplicateKey(_)));
}

#[tokio::test]
async fn get_contents_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = OntologyManager::new(dir.path());
    let user = Uuid::new_v4();
    let content = sample_turtle();

    mgr.upload(user, upload("rt", "schema.owl", &content))
        .await
        .unwrap();

    assert_eq!(mgr.get_contents(user, "rt").await.unwrap(), content);
}

#[tokio::test]
async fn delete_removes_file_and_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = OntologyManager::new(dir.path());
    let user = Uuid::new_v4();

    mgr.upload(user, upload("del", "s.ttl", b"x"))
        .await
        .unwrap();
    mgr.delete(user, "del").await.unwrap();

    assert!(mgr.list(user).await.unwrap().is_empty());
    assert!(
        !dir.path()
            .join(user.to_string())
            .join(stored_file_name("del").unwrap())
            .exists()
    );
    let err = mgr.get_contents(user, "del").await.unwrap_err();
    assert!(matches!(err, OntologyError::NotFound(_)));
}

#[tokio::test]
async fn format_validation() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = OntologyManager::new(dir.path());
    let user = Uuid::new_v4();

    // Rejected: no accepted extension and no content type naming a format.
    for bad in ["data.txt", "data.csv", "data.json", "noext"] {
        let result = mgr.upload(user, upload("bad", bad, b"x")).await;
        assert!(
            matches!(result, Err(OntologyError::UnsupportedFormat(_))),
            "Expected UnsupportedFormat for '{bad}', got {result:?}"
        );
    }

    // Python's nine accepted extensions, case-insensitive.
    let accepted = [
        ("a.owl", "xml"),
        ("b.RDF", "xml"),
        ("c.xml", "xml"),
        ("d.ttl", "turtle"),
        ("e.n3", "n3"),
        ("f.jsonld", "json-ld"),
        ("g.nt", "nt"),
        ("h.nq", "nquads"),
        ("i.trig", "trig"),
    ];
    for (i, (good, format)) in accepted.iter().enumerate() {
        let meta = mgr
            .upload(user, upload(&format!("k{i}"), good, b"x"))
            .await
            .unwrap();
        assert_eq!(meta.format.as_deref(), Some(*format), "{good}");
    }
    assert_eq!(mgr.list(user).await.unwrap().len(), accepted.len());
}

#[tokio::test]
async fn stored_files_build_a_resolver() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = OntologyManager::new(dir.path());
    let user = Uuid::new_v4();

    // Turtle uploaded under a name with no known extension, via its MIME type:
    // stored as `.owl`, it still parses because the recorded format is tried first.
    mgr.upload(
        user,
        OntologyUpload {
            content_type: Some("text/turtle".into()),
            ..upload("v", "vehicles", &sample_turtle())
        },
    )
    .await
    .unwrap();

    let sources = mgr
        .get_files(user, &["v"])
        .await
        .unwrap()
        .into_iter()
        .map(|file| file.into_source())
        .collect();
    let resolver = RdfLibOntologyResolver::new(OntologyFileInput::Sources(sources)).unwrap();
    assert!(resolver.is_loaded());
    assert!(
        resolver
            .find_closest_match("Car", "classes")
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn empty_state_operations() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = OntologyManager::new(dir.path());
    let user = Uuid::new_v4();

    assert!(mgr.list(user).await.unwrap().is_empty());

    let err = mgr.get_contents(user, "no-such-key").await.unwrap_err();
    assert!(matches!(err, OntologyError::NotFound(_)));

    let err = mgr.delete(user, "no-such-key").await.unwrap_err();
    assert!(matches!(err, OntologyError::NotFound(_)));
}

#[tokio::test]
async fn batch_upload() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = OntologyManager::new(dir.path());
    let user = Uuid::new_v4();

    let items = vec![
        OntologyUpload {
            description: Some("first".into()),
            ..upload("k1", "a.ttl", b"aaa")
        },
        upload("k2", "b.owl", b"bbb"),
        OntologyUpload {
            description: Some("third".into()),
            ..upload("k3", "c.rdf", b"ccc")
        },
    ];

    let results = mgr.upload_batch(user, items).await.unwrap();
    let keys: Vec<&str> = results.iter().map(|m| m.ontology_key.as_str()).collect();
    assert_eq!(keys, ["k1", "k2", "k3"]);
    assert_eq!(mgr.list(user).await.unwrap().len(), 3);
}

#[tokio::test]
async fn batch_upload_rejects_internal_duplicates() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = OntologyManager::new(dir.path());
    let user = Uuid::new_v4();

    let items = vec![upload("same", "a.ttl", b"x"), upload("same", "b.owl", b"y")];
    let err = mgr.upload_batch(user, items).await.unwrap_err();
    assert!(matches!(err, OntologyError::DuplicateKey(_)));
    assert!(mgr.list(user).await.unwrap().is_empty());
}

#[tokio::test]
async fn user_isolation() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = OntologyManager::new(dir.path());
    let u1 = Uuid::new_v4();
    let u2 = Uuid::new_v4();

    mgr.upload(u1, upload("shared", "a.ttl", b"user1"))
        .await
        .unwrap();
    mgr.upload(u2, upload("shared", "a.ttl", b"user2"))
        .await
        .unwrap();

    assert_eq!(mgr.get_contents(u1, "shared").await.unwrap(), b"user1");
    assert_eq!(mgr.get_contents(u2, "shared").await.unwrap(), b"user2");

    // Deleting from user1 does not affect user2
    mgr.delete(u1, "shared").await.unwrap();
    assert!(mgr.list(u1).await.unwrap().is_empty());
    assert_eq!(mgr.list(u2).await.unwrap().len(), 1);
}

#[tokio::test]
async fn keys_breaking_the_python_rule_are_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let mgr = OntologyManager::new(dir.path());
    let user = Uuid::new_v4();

    for bad_key in [
        "../escape",
        "foo/bar",
        "foo\\bar",
        "..",
        ".",
        "a\0b",
        "",
        "-x",
        "a b",
    ] {
        let result = mgr.upload(user, upload(bad_key, "a.ttl", b"data")).await;
        assert!(
            matches!(result, Err(OntologyError::InvalidKey(_))),
            "Expected InvalidKey for '{}', got {result:?}",
            bad_key.escape_debug()
        );
        assert!(matches!(
            mgr.get_contents(user, bad_key).await,
            Err(OntologyError::InvalidKey(_))
        ));
        assert!(matches!(
            mgr.delete(user, bad_key).await,
            Err(OntologyError::InvalidKey(_))
        ));
    }
    assert!(mgr.list(user).await.unwrap().is_empty());
}
