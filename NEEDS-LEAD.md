# Lead run required

The requested pre-push publication is held because the sandbox cannot complete the repository gate. Run the following from this checkout on a host with process inspection permitted, then push the exact commit if they pass.

```sh
export PATH="$HOME/.cargo/bin:$PATH"
~/bin/leased-build -- cargo fmt --check
~/bin/leased-build -- cargo clippy --all-targets -- -D warnings
~/bin/leased-build -- cargo test
python3 ~/.codex/skills/crisp-writing/scripts/check.py --diff origin/main --comments-only
```

The full test run reached the fleet-update tests but failed where `/bin/ps` is denied by the sandbox. It also hit stack-overflow failures in existing large ship command tests. The focused repair test passes on an 8 MiB test stack. The mutation check failed as required when `quarantine_unchecked_pr` was replaced with an immediate success.

Lane lessons applied. The repair fails closed on unreadable or mismatched heads, retries writes only in a bounded loop, and names the exact PR URL when closure remains unverified. The test covers retry, state re-check, draft fencing, and the handoff error.
