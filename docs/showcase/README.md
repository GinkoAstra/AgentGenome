# AgentGenome public showcase

This directory is the complete static site uploaded by the existing GitHub Pages workflow. The demo runs a scripted contact-cleaning exercise in the browser. It uses no API, credentials, user runs or model calls. It illustrates first-pass acceptance and a corrected duplicate count. The package and check tabs show excerpts.

## Preview

Run from the repository root.

```sh
python3 -m http.server 8000 --bind 127.0.0.1 --directory docs/showcase
```

Open [the English page](http://127.0.0.1:8000/) or [the Chinese page](http://127.0.0.1:8000/?lang=zh). Use the language switch to keep your place during playback. The hero starts the selected scenario from the beginning. The timeline lets you inspect any event, and selecting a node pauses playback to show its role.

## Verify

```sh
node --check docs/showcase/app.mjs
node --check docs/showcase/simulation.mjs
node --test rust/tests/showcase.test.mjs
```

Check both locales at phone and desktop widths. Switch to the revision scenario and verify that the first receipt reports a missing duplicate. Replay both paths, scrub the timeline, inspect the six layers, and navigate the code tabs with the arrow keys. Keep tests, private inputs and execution logs outside this directory.
