// Page behaviour that doesn't need 3D. The scene is loaded from here so a failure falls back to the plain layout.
const REPO = "https://github.com/codenameakshay/wtm-manager";
const LATEST = REPO + "/releases/latest/download/";
const $ = (selector) => document.querySelector(selector);
let announceTimer;
const announce = (message) => {
  const el = $("#status");
  if (!el) return;
  clearTimeout(announceTimer);
  el.textContent = "";
  announceTimer = setTimeout(() => { el.textContent = message; }, 30);
};

import("./scene.js?v=4").catch((error) => {
  console.warn("wtm: showing the page without 3D.", error);
  document.documentElement.classList.remove("ready");
  document.documentElement.classList.add("no-webgl");
});

// Offer the visitor's own platform first. Anything unknown keeps the neutral "See the downloads".
const agent = navigator.userAgent;
const handheld = /android|iphone|ipad|ipod|mobile/i.test(agent)
  || (/mac/i.test(agent) && navigator.maxTouchPoints > 1)
  || Boolean(navigator.userAgentData?.mobile);
const windows = !handheld && /windows/i.test(agent);
const linux = !handheld && !windows && /linux/i.test(agent);
const mac = !handheld && !windows && /macintosh/i.test(agent);
const main = $("[data-download-primary]");
function primary(href, label, note) {
  main.href = href;
  main.textContent = label;
  $("#hero-note").textContent = note;
  $("#all-downloads").hidden = false;
}
function neutral(note = "Free and open source.") {
  main.href = "#download";
  main.textContent = "See the downloads";
  $("#hero-note").textContent = note;
  $("#all-downloads").hidden = true;
}
const linuxApp = (arm) => primary(LATEST + `WTM-linux-${arm ? "aarch64" : "x86_64"}.deb`, "Download for Linux", `${arm ? "ARM64" : "x86_64"} .deb. Free and open source.`);
const applyLinuxFromUa = () => {
  if (/aarch64|arm64/i.test(agent)) linuxApp(true);
  else if (/x86_64|amd64|x64/i.test(agent)) linuxApp(false);
  else neutral();
};
const macApp = () => {
  primary(LATEST + "WTM-macOS.zip", "Download for macOS", "Apple Silicon. Free and open source.");
  $("#intel-note").hidden = false;
};

let winArchOk = /win64|wow64|x64|amd64/i.test(agent) && !/arm64|aarch64/i.test(agent);
let winRelease = null;
let archPending = false;
function updateWindowsHero() {
  if (!windows) return;
  if (!winRelease) {
    primary("#windows", "See Windows options", "Free and open source.");
    return;
  }
  const { tag, zip, hasPs1 } = winRelease;
  if (zip && !archPending) {
    if (winArchOk) primary(zip.browser_download_url, "Download for Windows", "x86_64. Free and open source.");
    else primary("#windows", "See Windows options", "The Windows app is x86_64 only. Free and open source.");
  } else if (!zip) {
    primary("#windows", "See Windows options", hasPs1 && winArchOk
      ? `There’s no Windows app in ${tag} yet. You can install the command line with PowerShell.`
      : `There’s no Windows download in ${tag} yet. You can build the command line from source.`);
  }
}

const hasArchHint = Boolean((mac || linux || windows) && navigator.userAgentData?.getHighEntropyValues);
if (handheld) {
  main.hidden = $("#hero-note").hidden = true;
  $('[data-copy="#site-link"]').hidden = $("#phone-note").hidden = $("#all-downloads").hidden = false;
} else if (windows) {
  updateWindowsHero();
} else if (!hasArchHint) {
  if (linux) applyLinuxFromUa();
  else if (mac) macApp();
}
// Chrome and Edge also know the processor and bitness. Safari and Firefox don't say, so the notes on the page cover them.
if (hasArchHint) {
  archPending = true;
  navigator.userAgentData.getHighEntropyValues(["architecture", "bitness"]).then(({ architecture, bitness } = {}) => {
    const is32 = Boolean(bitness && bitness !== "64");
    if (linux) {
      if (is32) neutral();
      else if (architecture === "arm") linuxApp(true);
      else if (architecture === "x86") linuxApp(false);
      else if (architecture) neutral();
      else applyLinuxFromUa();
    } else if (mac) {
      if (architecture === "x86") {
        primary("#cli", "Get the terminal version", "For Intel Macs. The app needs Apple Silicon. Free and open source.");
        $("#intel-note").hidden = true;
      } else {
        macApp();
      }
    } else if (windows) {
      if (is32 || (architecture && architecture !== "x86")) winArchOk = false;
      else if (architecture === "x86") winArchOk = true;
    }
  }).catch(() => {
    if (linux) applyLinuxFromUa();
    else if (mac) macApp();
  }).finally(() => {
    archPending = false;
    updateWindowsHero();
  });
}
if (windows) $("#palette-key").textContent = "Ctrl K";
else if (linux) $("#palette-key").textContent = "Super K";

// Every link works without this request, except on Windows: those files are only offered once a release has them.
fetch("https://api.github.com/repos/codenameakshay/wtm-manager/releases/latest")
  .then((response) => (response.ok ? response.json() : Promise.reject()))
  .then(({ tag_name: tag, published_at: published, assets }) => {
    if (!tag || !Array.isArray(assets)) return;
    const parsed = published ? new Date(published) : null;
    const date = parsed && !Number.isNaN(parsed.getTime()) ? parsed.toLocaleDateString("en", { year: "numeric", month: "long", day: "numeric" }) : "";
    $("#release").textContent = `Latest is ${tag}${date ? ` from ${date}` : ""}. `;
    const size = (asset) => (Number.isFinite(asset.size) ? (asset.size / 1048576).toFixed(1) + " MB" : "");
    for (const slot of document.querySelectorAll("[data-size]")) {
      const asset = assets.find((a) => a.name === slot.dataset.size);
      if (asset) slot.textContent = size(asset);
    }

    const zip = assets.find((a) =>
      typeof a.name === "string"
      && typeof a.browser_download_url === "string"
      && /^https:\/\//i.test(a.browser_download_url)
      && /^(wtm-gui-.*windows|wtm-windows).*\.zip$/i.test(a.name)
      && !/arm64|aarch64/i.test(a.name)
    );
    const hasPs1 = assets.some((a) => a.name === "wtm-installer.ps1");
    const file = $("#windows .file"), get = $("#windows .button");
    if (zip) {
      const name = document.createElement("code");
      name.textContent = zip.name;
      const bytes = size(zip);
      file.replaceChildren(name, bytes ? " " + bytes : "");
      get.href = zip.browser_download_url;
      get.textContent = "Download";
      get.hidden = false;
      get.setAttribute("aria-label", "Download for Windows, x86_64");
      $("#windows-note").hidden = false;
    } else {
      const link = document.createElement("a");
      link.href = hasPs1 ? "#powershell" : "#source";
      link.textContent = hasPs1 ? "install the command line with PowerShell" : "build the command line from source";
      file.replaceChildren(`Not in ${tag}. Until a release has it, `, link, ".");
      get.hidden = true;
    }
    winRelease = { tag, zip, hasPs1 };
    updateWindowsHero();
    // ponytail: v0.11.1 breaks zsh by naming a variable "status". The page's line works around it; drop the workaround once v0.11.1 is old news.
    if (tag !== "v0.11.1") $("#zsh-line").textContent = String.raw`printf '\neval "$(command wtm init zsh)"\n' >> ~/.zshrc`;
    $("#powershell").hidden = !hasPs1;
  })
  .catch(() => {});

// Recordings play only while they can be seen, and only by hand when the visitor prefers less motion.
const video = $("#demo");
const still = matchMedia("(prefers-reduced-motion: reduce)");
let seen = false, current = "tui", stopped = false, autoPaused = false; // stopped: the visitor paused it, so scrolling back must not restart it
const play = () => { if (seen && !stopped && !still.matches && !document.hidden) video.play().catch(() => {}); };
const pauseAuto = () => { if (!video.paused) { autoPaused = true; video.pause(); } };
video.addEventListener("play", () => { autoPaused = false; stopped = false; });
video.addEventListener("pause", () => {
  if (autoPaused) { autoPaused = false; return; }
  if (seen && !document.hidden) stopped = true;
});
new IntersectionObserver(([entry]) => {
  seen = entry.isIntersecting;
  if (seen) play(); else pauseAuto();
}, { threshold: 0.4 }).observe(video);
document.addEventListener("visibilitychange", () => { if (document.hidden) pauseAuto(); else play(); });
still.addEventListener("change", () => { if (still.matches) pauseAuto(); else play(); });
for (const button of document.querySelectorAll("[data-demo]")) {
  button.addEventListener("click", () => {
    const name = button.dataset.demo;
    stopped = false;
    if (name === current) { play(); return; }
    current = name;
    for (const other of document.querySelectorAll("[data-demo]")) other.setAttribute("aria-pressed", String(other === button));
    if (!video.paused) autoPaused = true;
    video.poster = `media/${name}.webp`;
    video.src = `media/${name}.mp4`;
    video.setAttribute("aria-label", `Recording of wtm ${name}`);
    announce(`Showing wtm ${name} recording.`);
    play();
  });
}

for (const button of document.querySelectorAll("[data-copy]")) {
  let timer;
  button.addEventListener("click", async () => {
    const code = button.dataset.copy ? $(button.dataset.copy) : button.previousElementSibling, label = button.dataset.label ??= button.textContent;
    clearTimeout(timer);
    try {
      await navigator.clipboard.writeText(code.textContent);
      button.textContent = "Copied";
      announce("Copied to clipboard.");
    } catch {
      getSelection()?.selectAllChildren(code);
      const hint = handheld ? "Selected" : /mac/i.test(agent) ? "Press ⌘C" : "Press Ctrl C";
      button.textContent = hint;
      const what = button.dataset.copy ? "Link" : "Command";
      announce(handheld ? `${what} selected.` : `${what} selected. ${hint} to copy.`);
    }
    timer = setTimeout(() => (button.textContent = label), 1600);
  });
}
