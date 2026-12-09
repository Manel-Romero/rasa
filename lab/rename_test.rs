use std::fs;
fn main() {
    match fs::rename("/etc/rasa-dir-test", "/etc/rasa-dir-moved") {
        Ok(()) => {
            eprintln!("FAIL_NO_EXDEV");
            std::process::exit(1);
        }
        Err(e) => {
            println!("RENAME_ERRNO={:?}", e.raw_os_error());
            assert_eq!(e.raw_os_error(), Some(18)); // EXDEV
            println!("OK_EXDEV_18");
        }
    }
}
