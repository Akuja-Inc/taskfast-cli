// SPDX-License-Identifier: MIT
//! Rule (wiki/Installation.md, "Docker"): the documented `docker run` lines name the
//! image of this repository and pass no program name, because the entry point is `taskfast`.

#[test]
fn docker_commands_name_this_image_and_no_program() {
    let repository = env!("CARGO_PKG_REPOSITORY");
    let slug = repository.trim_start_matches("https://github.com/");
    let expected = format!("ghcr.io/{}", slug.to_lowercase());

    for doc in ["README.md", "wiki/Installation.md"] {
        let path = format!("{}/../../{doc}", env!("CARGO_MANIFEST_DIR"));
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("read {path}: {e}"))
            .replace("\\\n", " ");
        let mut lines = 0;
        for line in text.lines().filter(|l| l.starts_with("docker run ")) {
            let mut words = line.split_whitespace();
            let Some(image) = words.find(|w| w.starts_with("ghcr.io/")) else {
                continue;
            };
            assert_eq!(image.split(':').next(), Some(expected.as_str()), "{doc}");
            assert_ne!(words.next(), Some("taskfast"), "{doc}: {line}");
            lines += 1;
        }
        assert!(lines > 0, "{doc}: no docker run line");
    }
}
