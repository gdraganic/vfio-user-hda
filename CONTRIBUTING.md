# Contributing to vfio-user-hda

Thanks for your interest. Bug reports, test results from guests not yet covered
(Linux, other Windows versions) and pull requests are all welcome.

## Reporting a problem

Open an issue with:

- the `vfio-user-hda` version or commit, and the command line you used;
- the Cloud Hypervisor version, and how the device was attached (`--user-device` or
  `add-user-device`);
- the guest OS and version, plus what the guest shows (Device Manager status, sound
  endpoints, `dmesg` / `aplay -l` on Linux);
- the `vfio-user-hda` log, ideally at `RUST_LOG=vfio_user_hda=debug`.

For security problems, follow [SECURITY.md](SECURITY.md) instead of opening a public
issue.

## Development

Read [AGENTS.md](AGENTS.md) first: it lists the layout, the invariants every change
must keep (never block the audio clock, treat the guest as hostile, capture reader
lifecycle, ...) and the gotchas of testing on a guest.

You need a stable Rust toolchain. Every change must pass the checks CI runs:

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

### Tests

- **A test for every behaviour change.** Change behaviour, add or update a unit test
  that drives the controller through its registers (see the tests at the bottom of
  `src/hda.rs` for the helpers). The test should fail without your change.
- **No timing luck.** Tests must not depend on lucky timing: assert on positions and
  byte counts with tolerances wide enough for a loaded CI runner.
- **Guest-visible changes.** For changes to register semantics, codec verbs,
  interrupts or pacing, please also run the end-to-end check in
  [docs/testing.md](docs/testing.md) on a real guest, and include its output in the
  pull request.

### Code guidelines

- **Treat the guest as hostile.** Validate every guest-programmed value before using
  it: use checked arithmetic on guest addresses, and bound every loop and allocation
  by something the device controls.
- **Never block the audio clock.** The ticker holds the device lock while streams
  advance. Nothing on that path may block: no file or socket I/O, no waiting on
  other threads. Use `src/sink.rs` for anything that writes to a file.
- **Follow the reference model.** Behaviour follows QEMU's `intel-hda` and
  `hda-codec` and the Intel High Definition Audio specification. When you deviate
  from either on purpose, say why in a comment.
- **Keep `unsafe` small**, and give every block a `// SAFETY:` comment.

## Pull requests

- Keep each pull request to one concern, and describe what changed and how you
  verified it.
- Use [Conventional Commits](https://www.conventionalcommits.org/) for commit
  messages, e.g. `fix(hda): gate RIRB overrun on OIC`, or
  `feat(codec): add a speaker-only codec`.
- Sign off every commit (`git commit -s`) to certify the
  [Developer Certificate of Origin](https://developercertificate.org/).

## License

By contributing you agree that your contributions are licensed under the
[Apache License, Version 2.0](LICENSE), the license of this project (see section 5 of
the license).
