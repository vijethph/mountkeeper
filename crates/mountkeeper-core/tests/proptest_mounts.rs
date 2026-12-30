use mountkeeper_core::mounts::{decode_octal, parse_mountinfo};
use proptest::prelude::*;

proptest! {
    /// The parser must never panic on arbitrary input.
    #[test]
    fn parser_never_panics(s in ".*") {
        let _ = parse_mountinfo(&s);
    }

    #[test]
    fn decode_octal_never_panics(s in ".*") {
        let _ = decode_octal(&s);
    }

    #[test]
    fn random_mountinfo_like_lines(s in ".*", n in 0u32..5) {
        let mut text = String::new();
        for _ in 0..n {
            text.push_str(&format!(
                "1 1 0:1 / {} rw - nfs4 srv:/exp vers=4,hard,rw\n",
                s.replace([' ', '\n'], "_")
            ));
        }
        let _ = parse_mountinfo(&text);
    }
}
