# Reporting a security issue

Email [help@amazynk.com](mailto:help@amazynk.com) with **Foundling security**
in the subject. Please keep the report private while we investigate.

Include the version or commit, operating system, expected behaviour, observed
impact and the smallest steps that demonstrate the problem safely. If an
input is essential, describe how to generate a synthetic example or identify
a public test file and its hash. We can arrange a private transfer if needed.

Never send a personal disk image, raw scan log, password, recovery key,
private document or unredacted file list. Avoid posting details in public
issues or community chat until the problem has been addressed.

## What to report privately

- A write to the source, a destination check that can be bypassed or a
  recovered file that escapes the chosen folder.
- A privileged helper that reads or changes something outside its intended
  scope, or a package that lets an unprivileged user replace the helper.
- A malformed image or file that crashes the app, exhausts resources or
  exposes data from another file.
- Disclosure of a secret, unexpected network traffic or an issue with a
  published installer or update.

## Supported versions

Foundling is in development. Security fixes currently target the main
branch. There is no supported stable release yet. For ordinary recovery
questions, see the [user guide](docs/usage.md) and [community](https://amazynk.com/discord/).
