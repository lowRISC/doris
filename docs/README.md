<!--
Copyright lowRISC and contributors.
Licensed under the Apache License, Version 2.0, see LICENSE for details.
SPDX-License-Identifier: Apache-2.0
-->

# doris documentation

The doris book, built with [mdbook](https://rust-lang.github.io/mdBook/) and
[mdbook-mermaid](https://github.com/badboy/mdbook-mermaid) for diagrams.

With [direnv](https://direnv.net/), the tools are on your path as soon as you enter
the repo (run `direnv allow` once). Without it, run `nix develop` first.

```sh
nix run .#docs             # live preview at http://localhost:3000, no dev shell needed
mdbook serve docs --open   # the same, from the dev shell
mdbook build docs          # writes docs/book/
nix build .#docs           # the whole site into ./result, as CI does: the book, with rustdoc under api/
nix fmt                    # format everything with treefmt
nix flake check            # formatting, docs build and link check, as CI runs
```

The book has a user guide with a page for each flow and step, a reference, an
architecture part, a developer guide and a roadmap. The main parts
describe doris as it is; anything designed but not built goes in the roadmap. See
`src/development/docs.md` for the conventions.

`mermaid.min.js` and `mermaid-init.js` were added by `mdbook-mermaid install docs`.
Rerun that command to update them when mdbook-mermaid is upgraded.

Pushes to `main` publish the book to GitHub Pages through
`.github/workflows/docs.yml`. Pull requests build it without publishing.
