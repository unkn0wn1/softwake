const invoke = window.__TAURI__?.core?.invoke;
const listen = window.__TAURI__?.event?.listen;

const hudOrb = document.getElementById("hud-orb");
const hudState = document.getElementById("hud-state");
const hudPhase = document.getElementById("hud-phase");
const hudDetail = document.getElementById("hud-detail");
const hudLevelBar = document.getElementById("hud-level-bar");
const hudSetupBanner = document.getElementById("hud-setup-banner");
const hudSetupDetail = document.getElementById("hud-setup-detail");
const hudFeed = document.getElementById("hud-feed");
const hudTextForm = document.getElementById("hud-text-form");
const hudTextInput = document.getElementById("hud-text-input");
const hudTextSend = document.getElementById("hud-text-send");

const btnWake = document.getElementById("hud-btn-wake");
const btnSleep = document.getElementById("hud-btn-sleep");
const btnHibernate = document.getElementById("hud-btn-hibernate");
const btnResume = document.getElementById("hud-btn-resume");
const btnMute = document.getElementById("hud-btn-mute");
const btnControls = document.getElementById("hud-controls");

const MAX_FEED_ITEMS = 40;

let currentState = "sleep";
let currentPhase = "idle";
let micMuted = false;
let activeAssistantBubble = null;

function updateControls() {
  hudOrb.className = `orb orb-${currentState}`;
  hudState.textContent = currentState;

  const phase = currentPhase || "idle";
  hudPhase.textContent = phase;
  hudPhase.className = `phase-pill phase-${phase}`;

  const isSleep = currentState === "sleep";
  const isAwake = currentState === "awake";
  const isHibernate = currentState === "hibernate";

  btnWake.disabled = !isSleep;
  btnWake.hidden = isHibernate;
  btnSleep.disabled = !isAwake;
  btnSleep.hidden = !isAwake;
  btnHibernate.disabled = isHibernate;
  btnHibernate.hidden = isHibernate;
  btnResume.hidden = !isHibernate;
  btnResume.disabled = !isHibernate;
  btnMute.textContent = micMuted ? "Unmute Mic" : "Mute Mic";

  hudTextInput.disabled = !isAwake;
  hudTextSend.disabled = !isAwake;
  hudTextInput.placeholder = isAwake
    ? "Speak or type a message…"
    : "Wake Softwake to type a turn…";
}

function applyStatus(status) {
  if (!status) return;
  currentState = status.state || "sleep";
  currentPhase = status.turn_phase || "idle";
  micMuted = Boolean(status.mic_muted);
  hudDetail.textContent =
    status.detail ||
    (status.capture_running ? "Listening locally" : "Capture off");
  if (typeof status.capture_level === "number") {
    applyAudioLevel(status.capture_level, false);
  } else if (!status.capture_running) {
    applyAudioLevel(0, false);
  }
  updateControls();
}

function applySetup(setup) {
  if (!setup || setup.ready) {
    hudSetupBanner.hidden = true;
    return;
  }
  hudSetupBanner.hidden = false;
  const missing = [];
  if (!setup.soul_ready) missing.push("soul pack");
  if (Array.isArray(setup.missing_models) && setup.missing_models.length > 0) {
    missing.push(...setup.missing_models);
  }
  const summary =
    missing.length > 0
      ? `Missing: ${missing.join(", ")}. Run \`softwaked setup\` / \`softwaked doctor\`.`
      : "Run `softwaked setup` and `softwaked doctor`.";
  hudSetupDetail.textContent = summary;
}

function applyAudioLevel(rms, speechActive) {
  const clamped = Math.max(0, Math.min(1, Number(rms) || 0));
  const pct = Math.min(100, Math.round(Math.sqrt(clamped) * 140));
  hudLevelBar.style.width = `${pct}%`;
  hudLevelBar.classList.toggle("speech-active", Boolean(speechActive));

  const scale = 1 + Math.min(0.28, clamped * 0.65);
  hudOrb.style.transform = `scale(${scale.toFixed(3)})`;
}

function appendBubble(role, text) {
  const el = document.createElement("div");
  el.className = `bubble bubble-${role}`;
  el.textContent = text;
  hudFeed.appendChild(el);
  while (hudFeed.children.length > MAX_FEED_ITEMS) {
    hudFeed.removeChild(hudFeed.firstChild);
  }
  hudFeed.scrollTop = hudFeed.scrollHeight;
  return el;
}

function handleDaemonEvent(ev) {
  if (!ev || !ev.event) return;
  switch (ev.event) {
    case "state_changed":
      currentState = ev.state || currentState;
      currentPhase = ev.turn_phase || "idle";
      micMuted = Boolean(ev.mic_muted);
      if (ev.detail) hudDetail.textContent = ev.detail;
      if (currentState !== "awake") {
        activeAssistantBubble = null;
      }
      if (!ev.capture_running) {
        applyAudioLevel(0, false);
      }
      updateControls();
      break;

    case "audio_level":
      applyAudioLevel(ev.rms, ev.speech_active);
      break;

    case "wake_detected":
      hudDetail.textContent = `Wake: "${ev.phrase}"`;
      break;

    case "sleep_detected":
      hudDetail.textContent = `Sleep: "${ev.phrase}"`;
      activeAssistantBubble = null;
      break;

    case "turn_phase_changed":
      currentPhase = ev.phase || "idle";
      updateControls();
      break;

    case "transcript":
      activeAssistantBubble = null;
      appendBubble("user", ev.text || "");
      break;

    case "assistant_delta":
      if (!activeAssistantBubble) {
        activeAssistantBubble = appendBubble("assistant", "");
      }
      activeAssistantBubble.textContent += ev.text || "";
      hudFeed.scrollTop = hudFeed.scrollHeight;
      break;

    case "turn_completed":
      if (activeAssistantBubble) {
        if (ev.reply) activeAssistantBubble.textContent = ev.reply;
        activeAssistantBubble = null;
      } else if (ev.reply) {
        appendBubble("assistant", ev.reply);
      }
      break;

    case "barge_in":
      activeAssistantBubble = null;
      hudDetail.textContent = "Barge-in interrupted speech";
      appendBubble("system", "Interrupted (barge-in)");
      break;

    case "error":
      activeAssistantBubble = null;
      hudDetail.textContent = ev.message || "Daemon error";
      appendBubble("error", ev.message || "Daemon error");
      break;

    default:
      break;
  }
}

async function runCmd(cmd, args = {}) {
  if (!invoke) return;
  try {
    const status = await invoke(cmd, args);
    applyStatus(status);
  } catch (err) {
    hudDetail.textContent = String(err);
  }
}

btnWake.addEventListener("click", () => runCmd("wake"));
btnSleep.addEventListener("click", () => runCmd("sleep"));
btnHibernate.addEventListener("click", () => runCmd("hibernate"));
btnResume.addEventListener("click", () => runCmd("resume"));
btnMute.addEventListener("click", () =>
  runCmd("set_mic_mute", { muted: !micMuted }),
);
btnControls.addEventListener("click", () => {
  if (invoke) invoke("show_settings").catch(() => {});
});

hudTextForm.addEventListener("submit", async (e) => {
  e.preventDefault();
  const text = hudTextInput.value.trim();
  if (!text || !invoke) return;
  hudTextInput.value = "";
  await runCmd("send_text_turn", { text });
});

async function init() {
  if (listen) {
    await listen("softwake://event", (e) => handleDaemonEvent(e.payload));
    await listen("softwake://status", (e) => applyStatus(e.payload));
    await listen("softwake://setup", (e) => applySetup(e.payload));
    await listen("softwake://disconnected", () => {
      hudState.textContent = "offline";
      hudPhase.textContent = "idle";
      hudPhase.className = "phase-pill phase-idle";
      hudDetail.textContent = "Daemon unreachable — waiting…";
      applyAudioLevel(0, false);
    });
  }

  if (invoke) {
    try {
      applyStatus(await invoke("status"));
    } catch {
      hudDetail.textContent = "Connecting to softwaked…";
    }
    try {
      applySetup(await invoke("setup_status"));
    } catch {
      // Daemon may still be starting; bridge will push softwake://setup on connect.
    }
  }
}

init();
