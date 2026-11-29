# cb-nlya — `tests/consumer-lib.sh` failed once in the gate on a local submodule clone

## What happened

One full `bash tests/gate` run on macOS was red in `tests/consumer-lib.sh`, in the
`consumer_with_submodule` case, with a change that touches neither the library nor that suite:

    fatal: failed to copy file to '.../alt/.git/modules/vendor/cerebro/objects/ac/1290af...': No such file or directory
    fatal: clone of '.../alt-cerebro-src' into submodule path '.../alt/vendor/cerebro' failed

`consumer_with_submodule` did not stop there: the suite went on and failed one assertion later, as
`consumer-root printed , wanted ...`. The suite passed on its own re-run and in the next three full
gate runs.

## Why

Not established. The message is a local clone failing to copy one object of the fixture's source
repository. A background `git gc`/maintenance repacking that source after its commit would fit,
but nothing was observed that shows it.

## Cost

One suite re-run and a note in the pull request.

## Prevent by

In `tests/lib/consumer.sh`, `consumer_with_submodule`: make the failed `submodule add` fail the
suite at that line (the function is called in `$( )`, where errexit did not stop it), and, if it
recurs, initialise the source repository with `gc.auto=0` and `maintenance.auto=false`.

## Seen before

No retrospective names it.
