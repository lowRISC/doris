// Copyright lowRISC and contributors.
// Licensed under the Apache License, Version 2.0, see LICENSE for details.
// SPDX-License-Identifier: Apache-2.0

// Open a diagram larger: a click on one shows it over the page, as wide and
// tall as the window allows. A click anywhere or Escape closes it.
(() => {
  const style = document.createElement("style");
  style.textContent = `
        pre.mermaid svg, .mermaid svg { cursor: zoom-in; }
        .diagram-zoom {
            position: fixed; inset: 0; z-index: 1000;
            display: flex; align-items: center; justify-content: center;
            padding: 2rem; box-sizing: border-box; overflow: auto;
            background: var(--bg); cursor: zoom-out;
        }
        .diagram-zoom svg {
            width: 100%; height: 100%;
            max-width: none !important; max-height: none;
        }
    `;
  document.head.appendChild(style);

  let open = null;
  const close = () => {
    if (open) {
      open.remove();
      open = null;
    }
  };

  document.addEventListener("click", (e) => {
    if (open) {
      close();
      return;
    }
    const svg = e.target.closest(".mermaid svg");
    if (!svg) {
      return;
    }
    const big = svg.cloneNode(true);
    // Mermaid caps a diagram at its natural width; let it fill the view.
    big.removeAttribute("width");
    big.removeAttribute("height");
    big.style.maxWidth = "none";
    open = document.createElement("div");
    open.className = "diagram-zoom";
    open.setAttribute("role", "dialog");
    open.setAttribute(
      "aria-label",
      "Diagram, enlarged. Click or press Escape to close.",
    );
    open.appendChild(big);
    document.body.appendChild(open);
  });

  document.addEventListener("keydown", (e) => {
    if (e.key === "Escape") {
      close();
    }
  });
})();
