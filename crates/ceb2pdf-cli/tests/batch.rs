use std::{fs, path::Path, process::Command};

#[test]
fn parallel_batch_rejects_same_stem_before_writing_any_output() {
    let dir = std::env::temp_dir().join(format!("ceb2pdf-batch-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data");
    for (name, sample) in [("a", "03_edu_canteen.ceb"), ("b", "05_env_livestock.ceb")] {
        fs::create_dir(dir.join(name)).unwrap();
        fs::copy(data.join(sample), dir.join(name).join("report.ceb")).unwrap();
    }
    let output = Command::new(env!("CARGO_BIN_EXE_ceb2pdf-cli"))
        .current_dir(&dir)
        .args([
            "-j",
            "2",
            "-f",
            "all",
            "-o",
            "out",
            "a/report.ceb",
            "b/report.ceb",
        ])
        .output()
        .unwrap();
    let files = fs::read_dir(dir.join("out")).unwrap().count();
    let separate = Command::new(env!("CARGO_BIN_EXE_ceb2pdf-cli"))
        .current_dir(&dir)
        .args(["-j", "2", "a/report.ceb", "b/report.ceb"])
        .output()
        .unwrap();
    assert!(separate.status.success(), "{separate:?}");
    let a = fs::read(dir.join("a/report.pdf")).unwrap();
    let b = fs::read(dir.join("b/report.pdf")).unwrap();
    assert!(a.starts_with(b"%PDF-") && b.starts_with(b"%PDF-"));
    assert_ne!(a, b);
    fs::remove_dir_all(&dir).unwrap();
    assert!(!output.status.success(), "silently overwrote another input");
    assert_eq!(files, 0);
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(
        error.contains("a/report.ceb") && error.contains("b/report.ceb"),
        "{error}"
    );
}
