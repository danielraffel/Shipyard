# Queue brake host validation

The focused queue-brake tests and clippy pass in the sandbox. The mandated full suite was started with:

```
PATH="$HOME/.cargo/bin:$PATH" ~/bin/leased-build --wait-secs 1800 -- cargo test --all-targets --locked --features ci-test-home
```

It could not complete here: multiple existing process-supervision tests fail or hang because `/bin/ps` is denied (`Operation not permitted`) and child-process custody tests time out in the restricted sandbox. Re-run the exact command on a host with process supervision before push/PR.
