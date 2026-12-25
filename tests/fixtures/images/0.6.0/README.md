# 0.6.0 golden image

**Everything here is test-only and public.** Never use these files for real data.

- `fs-encrypted.chonk`: the 0.2.0 recipe on an encrypted image with `recovery`, made with a public seed so that it can be rebuilt byte for byte. It has three key slots: a key file, a recovery code, and one of a kind no chonkfs knows (300 bytes).
- `test.key`: its key file (the secret spells `chonkfs TEST ONLY key - public!!`).
- `recovery-code.txt`: its recovery code, on the first line.

Read by `crates/chonkfs-core/tests/golden.rs` and, as fuzz seeds, by `crates/chonkfs-fuzz`. Regenerate as that test file says.
