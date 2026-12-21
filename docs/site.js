(() => {
  const root = document.documentElement;
  const themeButton = document.getElementById("theme");
  function showTheme() {
    const next = root.dataset.theme === "dark" ? "light" : "dark";
    themeButton.title = "Switch to " + next + " mode";
    themeButton.setAttribute("aria-label", themeButton.title);
  }
  showTheme();
  themeButton.hidden = false;
  themeButton.onclick = () => {
    root.dataset.theme = root.dataset.theme === "dark" ? "light" : "dark";
    try { localStorage.setItem("sandport-theme", root.dataset.theme); } catch {}
    showTheme();
  };

  const menu = document.getElementById("menu");
  const sidebar = document.getElementById("sections");
  const expanded = () => menu.getAttribute("aria-expanded") === "true";
  const closeMenu = () => menu.setAttribute("aria-expanded", "false");
  menu.hidden = false;
  menu.onclick = () => menu.setAttribute("aria-expanded", String(!expanded()));
  document.addEventListener("click", event => {
    if (expanded() && event.target instanceof Element && !menu.contains(event.target) &&
        (!sidebar.contains(event.target) || event.target.closest("a"))) closeMenu();
  });
  document.addEventListener("focusin", event => {
    if (event.target instanceof Node && event.target !== menu && !sidebar.contains(event.target)) closeMenu();
  });
  const sections = [...document.querySelectorAll("main section")];
  const links = [...sidebar.querySelectorAll('a[href^="#"]')];
  let current = links[0];
  function markSection() {
    const atEnd = window.scrollY + innerHeight >= root.scrollHeight - 2;
    const line = document.querySelector("header").offsetHeight + 64;
    const index = sections.findLastIndex(section => atEnd || section.getBoundingClientRect().top <= line);
    const active = links[Math.max(index, 0)];
    if (active === current) return;
    current.removeAttribute("aria-current");
    active.setAttribute("aria-current", "location");
    current = active;
  }
  markSection();
  window.addEventListener("scroll", markSection, { passive: true });
  window.addEventListener("resize", markSection);

  for (const figure of document.querySelectorAll("figure")) {
    const code = figure.querySelector("code");
    const button = document.createElement("button");
    button.type = "button";
    button.setAttribute("aria-live", "polite");
    button.innerHTML = '<svg class="icon" aria-hidden="true"><use href="#copy"/></svg><span>Copy</span>';
    figure.querySelector("figcaption").append(button);
    const label = button.querySelector("span");
    const icon = button.querySelector("use");
    let timer;
    button.onclick = async () => {
      try {
        await navigator.clipboard.writeText(code.textContent);
        label.textContent = "Copied";
        icon.setAttribute("href", "#check");
        button.classList.add("copied");
      } catch {
        window.getSelection().selectAllChildren(code);
        label.textContent = "Selected · copy manually";
      }
      clearTimeout(timer);
      timer = setTimeout(() => {
        label.textContent = "Copy";
        icon.setAttribute("href", "#copy");
        button.classList.remove("copied");
      }, 2400);
    };
  }

  const open = document.getElementById("open-search");
  if (/Mac|iPhone|iPad/.test(navigator.platform)) open.querySelector("kbd").textContent = "⌘ K";
  const dialog = document.querySelector("dialog");
  const input = dialog.querySelector("input");
  const results = dialog.querySelector("nav");
  const status = dialog.querySelector("p");
  const topics = sections.map((section, index) => ({
    title: links[index].textContent, id: section.id, text: section.textContent.toLowerCase(),
  }));
  function search() {
    const words = input.value.toLowerCase().trim().split(/\s+/);
    results.replaceChildren();
    for (const topic of topics) {
      if (!words.every(word => (topic.title.toLowerCase() + " " + topic.text).includes(word))) continue;
      const link = document.createElement("a");
      link.href = "#" + topic.id;
      link.textContent = topic.title;
      results.append(link);
    }
    status.textContent = results.childElementCount ? "" : "No matching sections. Try a shorter search.";
  }
  open.hidden = false;
  open.onclick = () => {
    closeMenu();
    input.value = "";
    search();
    dialog.showModal();
  };
  input.oninput = search;
  dialog.onkeydown = event => {
    const first = results.querySelector("a");
    if (event.key === "Enter" && event.target === input) {
      event.preventDefault();
      first?.click();
    } else if (event.key === "ArrowDown" || event.key === "ArrowUp") {
      event.preventDefault();
      const links = [input, ...results.querySelectorAll("a")];
      const index = links.findIndex(link => link === document.activeElement);
      links[(index + (event.key === "ArrowDown" ? 1 : -1) + links.length) % links.length].focus();
    }
  };
  results.onclick = () => dialog.close();
  document.addEventListener("keydown", event => {
    if (event.key === "Escape" && expanded()) {
      closeMenu();
      menu.focus();
    } else if (event.key.toLowerCase() === "k" && (event.ctrlKey || event.metaKey) && !dialog.open) {
      event.preventDefault();
      open.click();
    }
  });
})();
