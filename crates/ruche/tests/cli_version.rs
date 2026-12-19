use assert_cmd::Command;

#[test]
fn cli_prints_version() {
    let out = Command::cargo_bin("ruche")
        .unwrap()
        .arg("--version")
        .assert()
        .success();
    let stdout = String::from_utf8(out.get_output().stdout.clone()).unwrap();
    assert!(stdout.starts_with("ruche "), "sortie inattendue : {stdout}");
}
