(() => {
  "use strict";

  const map = document.getElementById("treemap");
  const back = document.getElementById("demo-back");
  const path = document.getElementById("demo-path");
  const summary = document.getElementById("demo-summary");
  const status = document.getElementById("demo-status");
  if (!map || !back || !path || !summary || !status) return;

  const sample = {
    name: "Demo drive",
    children: [
      {
        name: "Media", tone: "media", children: [
          { name: "Film.mov", size: 14 },
          { name: "Collection", children: [
            { name: "Feature-film.mp4", size: 6 },
            { name: "Behind-the-scenes.mov", size: 4 }
          ] },
          { name: "Clips", children: [
            { name: "Outdoor.mov", size: 5 },
            { name: "Studio.mov", size: 3 }
          ] }
        ]
      },
      {
        name: "Photos", tone: "photos", children: [
          { name: "Trips", children: [
            { name: "Mountain photos.zip", size: 6 },
            { name: "Coast photos.zip", size: 5 }
          ] },
          { name: "Studio", children: [
            { name: "Raw originals.zip", size: 7 },
            { name: "Exports.zip", size: 2 }
          ] }
        ]
      },
      {
        name: "Projects", tone: "projects", children: [
          { name: "Archive", children: [
            { name: "Project archive.tar", size: 8 }
          ] },
          { name: "Workspace", children: [
            { name: "Build output.zip", size: 4 },
            { name: "Assets.zip", size: 2 }
          ] }
        ]
      },
      {
        name: "Downloads", tone: "downloads", children: [
          { name: "Setup.iso", size: 4 },
          { name: "Archives", children: [
            { name: "Design assets.zip", size: 4 },
            { name: "Sample library.zip", size: 2 }
          ] }
        ]
      },
      {
        name: "Documents", tone: "documents", children: [
          { name: "Research", children: [
            { name: "Research archive.zip", size: 3 }
          ] },
          { name: "Notes", children: [
            { name: "Scanned notebooks.zip", size: 1 }
          ] }
        ]
      }
    ]
  };

  function prepare(node, inheritedTone) {
    node.tone = node.tone || inheritedTone || "media";
    if (node.children) {
      node.children.forEach(child => prepare(child, node.tone));
      node.size = node.children.reduce((total, child) => total + child.size, 0);
    }
  }
  prepare(sample);
  const history = [sample];
  let selectedFile = null;

  function partition(items, rect) {
    if (items.length === 1) return [{ node: items[0], ...rect }];
    const total = items.reduce((sum, node) => sum + node.size, 0);
    let split = 1;
    let firstSize = items[0].size;
    while (split < items.length - 1) {
      const nextSize = firstSize + items[split].size;
      if (Math.abs(total / 2 - nextSize) >= Math.abs(total / 2 - firstSize)) break;
      firstSize = nextSize;
      split += 1;
    }
    const fraction = firstSize / total;
    const first = { ...rect };
    const second = { ...rect };
    if (rect.width >= rect.height) {
      first.width *= fraction;
      second.x += first.width;
      second.width -= first.width;
    } else {
      first.height *= fraction;
      second.y += first.height;
      second.height -= first.height;
    }
    return [
      ...partition(items.slice(0, split), first),
      ...partition(items.slice(split), second)
    ];
  }

  function textSpan(className, text) {
    const span = document.createElement("span");
    span.className = className;
    span.textContent = text;
    return span;
  }

  function focusLocation() {
    path.focus({ preventScroll: true });
  }

  function open(node) {
    if (node.children) {
      selectedFile = null;
      history.push(node);
      render();
      status.textContent = `${node.name} opened. Click a folder to expand it, or Back to return.`;
      focusLocation();
    } else {
      selectedFile = node;
      map.querySelectorAll(".is-selected").forEach(tile => {
        tile.classList.remove("is-selected");
        tile.removeAttribute("aria-pressed");
      });
      const selected = Array.from(map.children).find(tile => tile.dataset.name === node.name);
      if (selected) {
        selected.classList.add("is-selected");
        selected.setAttribute("aria-pressed", "true");
      }
      status.textContent = `${node.name} · ${node.size} GB · Sample file. In SpaceWiz, file details also show its location.`;
    }
  }

  function render() {
    const focusedName = document.activeElement?.closest("#treemap .map-tile")?.dataset.name;
    const current = history[history.length - 1];
    const items = [...current.children].sort((a, b) => b.size - a.size);
    const tiles = partition(items, { x: 0, y: 0, width: map.clientWidth, height: map.clientHeight });
    const fragment = document.createDocumentFragment();
    tiles.forEach(tile => {
      const node = tile.node;
      const button = document.createElement("button");
      button.type = "button";
      button.className = `map-tile ${node.tone}`;
      button.dataset.name = node.name;
      if (selectedFile === node) {
        button.classList.add("is-selected");
        button.setAttribute("aria-pressed", "true");
      }
      button.setAttribute("aria-description", node.children ? "Sample folder. Activate to expand." : "Sample file. Activate to inspect.");
      button.style.position = "absolute";
      button.style.left = `${tile.x + 2}px`;
      button.style.top = `${tile.y + 2}px`;
      button.style.width = `${Math.max(1, tile.width - 4)}px`;
      button.style.height = `${Math.max(1, tile.height - 4)}px`;
      button.append(textSpan("tile-name", node.name), textSpan("tile-size", `${node.size} GB`));
      if (node.children && tile.width > 115 && tile.height > 125) {
        const preview = textSpan("tile-preview", "");
        preview.setAttribute("aria-hidden", "true");
        node.children.slice(0, 3).forEach(child => preview.append(textSpan("", child.name)));
        button.append(preview);
      }
      button.addEventListener("click", () => open(node));
      fragment.append(button);
    });
    map.classList.add("is-enhanced");
    map.replaceChildren(fragment);
    if (focusedName) {
      Array.from(map.children).find(tile => tile.dataset.name === focusedName)?.focus({ preventScroll: true });
    }
    path.textContent = current.name;
    path.title = history.map(node => node.name).join(" / ");
    summary.textContent = `${current.size} GB · ${items.length} ${items.length === 1 ? "item" : "items"}`;
    back.disabled = history.length === 1;
  }

  back.addEventListener("click", () => {
    if (history.length > 1) {
      selectedFile = null;
      history.pop();
      render();
      status.textContent = "Click a folder to expand it.";
      focusLocation();
    }
  });
  document.querySelector(".preview-label").textContent = "Interactive preview";
  render();
  if ("ResizeObserver" in window) {
    new ResizeObserver(render).observe(map);
  } else {
    window.addEventListener("resize", render);
  }
})();
