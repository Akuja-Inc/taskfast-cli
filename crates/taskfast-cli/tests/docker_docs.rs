// SPDX-License-Identifier: MIT
//! The documented `docker run` lines.

#[test]
fn docker_commands_name_this_image_and_no_program() {
    let repository = env!("CARGO_PKG_REPOSITORY");
    let slug = repository.trim_start_matches("https://github.com/");
    let expected = format!("ghcr.io/{}", slug.to_lowercase());

    for (doc, examples) in [("README.md", 1), ("wiki/Installation.md", 2)] {
        let path = format!("{}/../../{doc}", env!("CARGO_MANIFEST_DIR"));
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("read {path}: {e}"))
            .replace("\\\n", " ");
        let mut lines = 0;
        for line in text.lines().map(str::trim_start) {
            if !line.starts_with("docker run ") {
                continue;
            }
            let mut words = line.split_whitespace();
            let image = words.find(|w| w.starts_with("ghcr.io/"));
            let name = image.and_then(|i| i.split(':').next());
            assert_eq!(name, Some(expected.as_str()), "{doc}: {line}");
            assert_ne!(words.next(), Some("taskfast"), "{doc}: {line}");
            lines += 1;
        }
        assert!(
            lines == examples,
            "{doc}: want {examples}, found {lines}: no docker run line may be added or lost"
        );
    }
}
