# Relay v2

Replace the relay, one gateway at a time.

## Contents

1. [Firmware](#firmware)
2. [Rollout](#rollout)

## Firmware

It has to fit in 64 KiB.

- [x] Pick a ring buffer
- [ ] **Relay task:** move frames off the interrupt
  ([#40](https://example.com/40)).

  Keep the old path behind a flag.

  - [x] a host test
  - [ ] no drops at `40` tags

  ```sh
  - [ ] not a task
  ```
- Notes for whoever flashes it.

### Checks

1. [ ] Bench test
2. [ ] Field test

   Outside, with metal nearby.

Then wait a day.

3. [ ] Sign off

## Rollout

### [ ] Swap the first gateway

At night.

#### Order

- [ ] back up its config
- Then flash it.

### Background

Nobody remembers why there are two.
