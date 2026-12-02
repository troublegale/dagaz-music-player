use dagaz_protocol::Quality;
use dagaz_windows::downloads::resolve_download;
use serde::Deserialize;

#[derive(Deserialize)]
struct Case {
    existing: Quality,
    requested: Quality,
    force: bool,
    reuse: bool,
}

#[test]
fn shared_download_quality_contract() {
    let cases: Vec<Case> = serde_json::from_str(include_str!(
        "../../../fixtures/contract/download-policy.json"
    ))
    .unwrap();
    assert!(cases.len() >= 6);
    for case in cases {
        assert_eq!(
            case.reuse,
            resolve_download(Some(case.existing), case.requested, case.force)
        );
    }
}
