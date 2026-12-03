<!--
Copyright lowRISC and contributors.
Licensed under the Apache License, Version 2.0, see LICENSE for details.
SPDX-License-Identifier: Apache-2.0
-->

# Third-party notices

doris is licensed under the [Apache License, Version 2.0](LICENSE). The repository also holds the three files below, which others wrote and which keep their own licences. The full text of each licence named here is in [`LICENSES/`](LICENSES/), and [`REUSE.toml`](REUSE.toml) records the same licensing for `reuse lint`.

Each file is a minified bundle of a project and the packages it depends on. The notices a bundle's authors kept in it are listed under it, as the bundle states them; the bundle itself keeps them in its comments. For the complete list of a project's dependencies at that version, see its `package.json` upstream.

## plotly.js 4.3.0: `assets/plotly.min.js`

Built into the doris binary, and copied beside the metrics pages a run writes, to draw their charts. From <https://github.com/plotly/plotly.js>.

```text
Copyright 2012-2026, Plotly, Inc.
All rights reserved.
Licensed under the MIT license
```

Licences: [MIT](LICENSES/MIT.txt), and [BSD-3-Clause](LICENSES/BSD-3-Clause.txt) for the parts below that use it.

Notices kept in the bundle:

- **MapLibre GL JS** 6.11.2: BSD-3-Clause. Full text: <https://github.com/maplibre/maplibre-gl-js/blob/v6.11.2/LICENSE.txt>.
- **ieee754**: BSD-3-Clause. Feross Aboukhadijeh.
- **buffer**, the buffer module from node.js for the browser: MIT. Feross Aboukhadijeh.
- **safe-buffer**: MIT. Feross Aboukhadijeh.
- **Native Promise Only** 0.8.1: MIT. (c) Kyle Simpson.
- **polybooljs**: MIT. Copyright 2016 Sean Connelly.
- **object-assign**: MIT. (c) Sindre Sorhus.

## mermaid 11.6.0: `docs/mermaid.min.js`

Loaded by the documentation book to draw its diagrams. Installed by `mdbook-mermaid install`, from <https://github.com/mermaid-js/mermaid>.

```text
MIT Licensed. Copyright (c) 2014 - 2022 Knut Sveidqvist
```

The bundle includes MIT, ISC, BSD-3-Clause and Apache-2.0 components. Glyphs used in KaTeX SVG images carry the [SIL Open Font License 1.1](LICENSES/OFL-1.1.txt). DOMPurify offers a choice of Apache-2.0 or MPL-2.0.

Notices kept in the bundle:

- **DOMPurify** 3.2.4: Apache-2.0 or MPL-2.0, at the user's choice ([Apache-2.0](LICENSES/Apache-2.0.txt), [MPL-2.0](LICENSES/MPL-2.0.txt)). (c) Cure53 and other contributors. Full text: <https://github.com/cure53/DOMPurify/blob/3.2.4/LICENSE>.
- **js-yaml** 4.1.0: MIT.
- **Lodash** (custom build): MIT. Copyright OpenJS Foundation and other contributors. Based on Underscore.js 1.8.3, Copyright Jeremy Ashkenas, DocumentCloud and Investigative Reporters & Editors.
- **cytoscape**: MIT. Its own bundled notices: Promises/A+ Thenable 1.1.1, Copyright (c) 2013-2014 Ralf S. Engelschall, MIT; an event object based on jQuery's, MIT; a Bézier curve function generator, Copyright Gaetan Renaudeau, MIT; a Runge-Kutta spring physics function generator, adapted from Framer.js, copyright Koen Bok, MIT.

The [Mermaid third-party notices](docs/src/mermaid-notices.txt) give the upstream licence texts for the package versions in the release source map, including KaTeX 0.16.11. The documentation site ships the same file alongside the bundle.

## mdbook-mermaid's loader: `docs/mermaid-init.js`

Starts mermaid in the book with its light or dark theme. Installed by `mdbook-mermaid install`, from <https://github.com/badboy/mdbook-mermaid>, under the [MPL-2.0](LICENSES/MPL-2.0.txt). It is unmodified; its source is that repository.
