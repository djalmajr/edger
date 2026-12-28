# Property tests of the pure rules

Each test states a rule and runs it against the real code with thousands of
generated inputs. A failure is reduced to the smallest input that shows it.

```sh
cd tests/properties
cargo test                                # a new search at every run
PBT_SEED=1 cargo test                     # what CI runs on a pull request
./search.sh                               # the weekly search
```

The report of a failure has the line `Replay natively: PBT_REPLAY=...`, which runs
that input again. After the correction, pin it with `.example(...)` in its test.

The package is outside the workspace because its tool, `tear-pbt`, comes from a
repository: the image and the server do not depend on it.

## Writing one

- Call the function that the server uses. Do not write the rule again in the test:
  compare two parts of the server, or the server with an independent reader (`url`
  reads an address as a browser does).
- Give the generator few and similar words. Two random texts are never equal.
- Use `.cover(...)` when the rule only says something about a part of the inputs, or
  a generator that never gets there passes for ever.
- See it fail: break the rule in the server, run the test, and put the rule back.
