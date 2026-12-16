# Contributing to Foundling

A useful report can be as small as a misleading label, a keyboard trap or
a photo that the app called complete even though part was missing. Please
follow the [code of conduct](CODE_OF_CONDUCT.md).

## Reporting a problem

Search the existing issues first. Include the Foundling version, operating
system, file system if known and the steps that reproduced the problem.
Explain what you expected and what happened. An example that runs in demo
mode or uses a public fixture is especially useful.

Keep personal data private. Drive images, logs, scan reports and screenshots
can expose deleted documents, names and paths. Never attach an unlock key,
a personal drive image or a file you do not have permission to share.
Describe the problem in words when a safe reproduction is unavailable.
For a possible security problem, use the [private reporting process](SECURITY.md).

## Making a change

1. Follow the [build instructions](HACKING.md). Read the relevant section of
   the [architecture guide](docs/architecture.md) before changing a reader,
   the helper or a recovery decision.
2. Keep the change focused. Reproduce the problem with a small synthetic
   test or a public image identified by its source and hash.
3. Include tests for incomplete reads and misleading evidence. A recovery
   improvement should account for incorrect results as well as additional
   matches. Preserve the read-only source and destination checks.
4. Update [features](docs/features.md), the [feature map](docs/feature-map.html)
   and the architecture guide when support changes. Follow the
   [translation guide](docs/translations.md) for any window text.
5. Run the [checks](HACKING.md#checks) and describe the systems tested,
   any skipped checks and any remaining limitations in the pull request.

Do not commit drive images, recovered files, signing credentials or working
fuzz corpora. Attribute third-party code in the source and
[notices](docs/THIRD-PARTY.md). Changes to bundled crates also need a note
in [vendor/README.md](vendor/README.md).

## Other ways to help

Review a translation, try the demo with a screen reader, check a guide on
a fresh machine or help someone in the [community](https://amazynk.com/discord/?source=foundling).
When helping someone who has lost data, explain the risks and avoid
promising that a file will come back.
