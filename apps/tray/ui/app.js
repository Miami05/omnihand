// omnihand pairing window. Plain JS, no bundler. Everything that comes from
// other devices (names) is set with textContent, never as HTML.
"use strict";

const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const $ = (id) => document.getElementById(id);
const boxes = Array.from(document.querySelectorAll("#boxes input"));

function say(text, isError) {
  const m = $("message");
  m.textContent = text || "";
  m.classList.toggle("error", !!isError);
}

function tab(show) {
  $("tab-show").classList.toggle("active", show);
  $("tab-enter").classList.toggle("active", !show);
  $("pane-show").hidden = !show;
  $("pane-enter").hidden = show;
  say("");
}

// ---- status ----

// The pairing state last reported by the engine (never set locally, so a
// status event that was already on its way when a code was shown cannot hide
// the new code).
let lastPairing = "idle";

// The newest view shown so far: a status event and the reply to the
// "status" command can arrive out of order, and an older view must never
// paint over a newer one (e.g. hide a "Not saved" notice).
let lastSeq = 0;
// Forget asks "Also remove <name> from your other devices?" inline: the id
// being asked about (survives the redraws a status change causes).
let forgetAsk = null;
// Device id -> why the last "Send copy" to it sent nothing. Shown in the
// device's row, next to the button (the message line is far up, out of view).
const sendErrors = new Map();
// After "My device": { id, name, others } while "Also connect ... with your
// other devices" is open.
let introAsk = null;
// Devices with a command under way (forget everywhere / introduce can take up
// to ~35 s, switches wait for the engine): their buttons stay disabled, so a
// second click cannot start a second or contradicting command.
const busy = new Set();
// The newest status shown (the questions read the device names from it).
let lastStatus = null;

// A timed "Pause 60 s" counts down here too.
function showPauseLeft(left) {
  const pauseLeft = $("pause-left");
  pauseLeft.hidden = !left;
  pauseLeft.textContent = left || "";
}

function render(s) {
  if (typeof s.seq === "number") {
    if (s.seq < lastSeq) return;
    lastSeq = s.seq;
  }
  $("headline").textContent = s.headline;
  $("dot").classList.toggle("on", s.connected_count > 0);

  // Save errors, "pair again", a held-back password: shown until over.
  const notices = $("notices");
  notices.replaceChildren();
  for (const n of s.notices || []) {
    const li = document.createElement("li");
    li.textContent = n;
    notices.append(li);
  }
  notices.hidden = !(s.notices && s.notices.length);

  // Always the engine's value: switching on waits for the confirmation, and a
  // "Cancel" leaves it off.
  $("passwords").checked = !!s.passwords;
  const pwLine = $("passwords-line");
  pwLine.hidden = !s.passwords_line;
  pwLine.textContent = s.passwords_line || "";
  pwLine.classList.toggle("warn", !!s.passwords_warn);

  // The last copy was made in an excluded app and not synced.
  const skipped = $("skipped");
  skipped.hidden = !s.skipped_note;
  skipped.textContent = s.skipped_note || "";

  // A copy that looks like a password is held back (the text is never here).
  $("held").hidden = !s.held_suspect;
  // Nothing is sent while paused: the button waits for the pause to end.
  $("send-held").disabled = !!s.paused;
  $("held-paused").hidden = !s.paused;

  showPauseLeft(s.pause_left);

  // "Never sync copies from...": app ids, set with textContent.
  const ignored = $("ignored");
  ignored.replaceChildren();
  if (!s.ignore_apps || s.ignore_apps.length === 0) {
    const li = document.createElement("li");
    li.className = "empty";
    li.textContent = "No apps excluded. Use \"Exclude <app>\" in the tray menu.";
    ignored.append(li);
  }
  for (const id of s.ignore_apps || []) {
    const li = document.createElement("li");
    const name = document.createElement("span");
    name.className = "name";
    name.textContent = id;
    name.title = id;
    const b = document.createElement("button");
    b.textContent = "Remove";
    b.addEventListener("click", async () => {
      try {
        await invoke("remove_ignored", { id });
      } catch (e) {
        say(String(e), true);
      }
    });
    li.append(name, b);
    ignored.append(li);
  }
  const note = $("shortcut-note");
  note.hidden = !s.shortcut_note;
  note.textContent = s.shortcut_note || "";

  lastStatus = s;
  renderQuestions(s);

  const list = $("devices");
  list.replaceChildren();
  if (s.devices.length === 0) {
    const li = document.createElement("li");
    li.className = "empty";
    li.textContent = "No devices yet - pair one above.";
    list.append(li);
  }
  for (const d of s.devices) {
    list.append(deviceItem(d));
  }

  // A shown code stops working as soon as the engine leaves "waiting" for any
  // reason: paired, failed, cancelled, replaced by "Enter code" (joining), or
  // the engine restarted (idle). Hide it then. Outcome messages only for a
  // code shown here; "Enter code" reports directly.
  if (s.pairing !== lastPairing) {
    if (lastPairing === "waiting") {
      $("code-box").hidden = true;
      if (s.pairing === "paired") {
        say(`Paired with ${s.pairing_detail}.`);
      } else if (s.pairing === "failed") {
        say(s.pairing_detail, true);
      }
    }
    lastPairing = s.pairing;
  }
}

function button(text, onClick, className) {
  const b = document.createElement("button");
  b.textContent = text;
  if (className) b.className = className;
  b.addEventListener("click", async () => {
    try {
      await onClick();
    } catch (e) {
      say(String(e), true);
    }
  });
  return b;
}

function switchRow(label, checked, disabled, key, onChange) {
  const row = document.createElement("label");
  row.className = "switch small";
  const box = document.createElement("input");
  box.type = "checkbox";
  box.checked = !!checked;
  box.disabled = !!disabled || busy.has(key);
  box.addEventListener("change", async () => {
    // Shown as the engine has it until its status event says otherwise.
    box.checked = !box.checked;
    if (busy.has(key)) return;
    busy.add(key);
    box.disabled = true;
    try {
      await onChange(!box.checked);
    } catch (e) {
      say(String(e), true);
    } finally {
      busy.delete(key);
      if (lastStatus) render(lastStatus);
    }
  });
  const text = document.createElement("span");
  text.textContent = label;
  row.append(box, text);
  return row;
}

function deviceItem(d) {
  const li = document.createElement("li");
  li.className = "device";
  const name = document.createElement("span");
  name.className = "name";
  name.textContent = d.name;
  name.title = d.id;
  const state = document.createElement("span");
  state.className = "state";
  state.textContent = d.state;
  li.append(name, state);
  if (!d.paired) return li;
  if (d.connected) {
    li.append(button("Send copy", async () => {
      let error = null;
      try {
        await invoke("send_to", { id: d.id });
      } catch (e) {
        error = String(e);
      }
      if (error) sendErrors.set(d.id, error);
      else sendErrors.delete(d.id);
      if (lastStatus) render(lastStatus);
    }));
  }
  if (forgetAsk === d.id) {
    const q = document.createElement("div");
    q.className = "ask";
    const text = document.createElement("span");
    text.textContent = `Also remove ${d.name} from your other devices?`;
    const yes = button("Yes", () => doForget(d.id, true), "primary");
    const no = button("No", () => doForget(d.id, false));
    const cancel = button("Cancel", async () => {
      forgetAsk = null;
      render(lastStatus);
    }, "link");
    for (const b of [yes, no, cancel]) b.disabled = busy.has(d.id);
    q.append(text, yes, no, cancel);
    li.append(q);
    setTimeout(() => yes.focus(), 0);
    return li;
  }
  li.append(button("Forget", async () => {
    // Nobody else to tell: no question, a plain forget.
    const others = lastStatus.devices.some((x) => x.owner === "mine" && x.id !== d.id && x.paired);
    if (!others) return doForget(d.id, false);
    forgetAsk = d.id;
    render(lastStatus);
  }));
  const switches = document.createElement("div");
  switches.className = "switches";
  const unasked = d.owner === "unasked";
  switches.append(
    switchRow("Receives my copies automatically", d.auto, unasked, `sw:${d.id}`, (on) =>
      // Only the toggled switch: the app merges it into what is saved now.
      invoke("set_trust", { id: d.id, auto: on, passwords: null })),
    switchRow("Also receives my passwords", d.passwords_allowed, unasked, `sw:${d.id}`, (on) =>
      invoke("set_trust", { id: d.id, auto: null, passwords: on })),
  );
  li.append(switches);
  if (sendErrors.has(d.id)) {
    const why = document.createElement("p");
    why.className = "send-error";
    why.setAttribute("role", "alert");
    why.textContent = sendErrors.get(d.id);
    li.append(why);
  }
  return li;
}

async function doForget(id, everywhere) {
  if (busy.has(id)) return;
  busy.add(id);
  if (lastStatus) render(lastStatus); // the question stays, buttons off
  say(everywhere ? "Removing the device everywhere..." : "");
  try {
    await invoke("forget", { id, everywhere });
    say("");
  } catch (e) {
    say(String(e), true);
  } finally {
    busy.delete(id);
    forgetAsk = null;
    if (lastStatus) render(lastStatus);
  }
}

function question(text, buttons, off) {
  for (const b of buttons) b.disabled = !!off;
  const box = document.createElement("div");
  box.className = "ask";
  const p = document.createElement("p");
  p.textContent = text;
  box.append(p, ...buttons);
  return box;
}

function renderQuestions(s) {
  const area = $("questions");
  area.replaceChildren();
  for (const id of s.ask_owner || []) {
    const d = s.devices.find((x) => x.id === id);
    if (!d) continue;
    const answer = (mine) => async () => {
      const others = s.devices.filter((x) => x.owner === "mine" && x.id !== id && x.paired);
      await invoke("answer_owner", { id, mine });
      if (mine && others.length) {
        introAsk = { id, name: d.name, others: others.map((x) => x.name) };
        if (lastStatus) render(lastStatus);
      }
    };
    area.append(question(`Is ${d.name} your device or someone else's?`, [
      button("My device", answer(true), "primary"),
      button("Someone else's", answer(false)),
    ]));
  }
  if (introAsk) {
    const ask = introAsk;
    const done = () => {
      introAsk = null;
      if (lastStatus) render(lastStatus);
    };
    area.append(question(
      `Also connect ${ask.name} with your other devices: ${ask.others.join(", ")}?`,
      [
        button("Connect", async () => {
          if (busy.has(ask.id)) return;
          busy.add(ask.id);
          if (lastStatus) render(lastStatus); // buttons off
          say("Connecting the devices...");
          try {
            await invoke("introduce", { id: ask.id });
            say("");
          } catch (e) {
            say(String(e), true);
          } finally {
            busy.delete(ask.id);
            introAsk = null;
            if (lastStatus) render(lastStatus);
          }
        }, "primary"),
        button("Not now", async () => done()),
      ],
      busy.has(ask.id),
    ));
  }
  area.hidden = !area.children || area.children.length === 0;
}

// ---- passwords ----

$("passwords").addEventListener("change", async (e) => {
  const on = e.target.checked;
  // Shown as before until the engine says otherwise (status event).
  e.target.checked = !on;
  try {
    await invoke("set_passwords", { on });
  } catch (err) {
    say(String(err), true);
  }
});

$("send-held").addEventListener("click", async () => {
  try {
    await invoke("send_held");
  } catch (err) {
    say(String(err), true);
  }
});

// ---- show a code ----

// Numbers the "Show a code" requests; a Cancel counts too. Only the reply to
// the newest request may show its code: replies can arrive out of order, and
// a code from an older request was replaced or cancelled (Sol, review of
// 1b1eaf8). One request at a time: the button is off while one is under way.
let codeRequest = 0;
// The newest request that asked the engine for a code (not counting cancels).
let lastShow = 0;

$("show-code").addEventListener("click", async () => {
  const button = $("show-code");
  if (button.disabled) return;
  button.disabled = true;
  const mine = ++codeRequest;
  lastShow = mine;
  say("");
  try {
    const c = await invoke("show_code");
    if (mine !== codeRequest) {
      // Cancelled while it was on its way. If no newer code was asked for
      // since (that one replaces this one in the engine), make sure this
      // code does not stay valid with nothing on screen.
      if (mine === lastShow) invoke("cancel_pairing").catch(() => {});
      return;
    }
    $("pin").textContent = `${c.pin.slice(0, 3)} ${c.pin.slice(3)}`;
    $("conn-code").textContent = c.code;
    $("code-box").hidden = false;
    say("Waiting for the other device (up to 5 minutes)...");
  } catch (e) {
    if (mine === codeRequest) say(String(e), true);
  } finally {
    if (mine === codeRequest) button.disabled = false;
  }
});

$("cancel").addEventListener("click", async () => {
  codeRequest++;
  $("code-box").hidden = true;
  $("show-code").disabled = false;
  say("");
  await invoke("cancel_pairing");
});

// ---- enter a code (6 boxes) ----

function pinValue() {
  return boxes.map((b) => b.value).join("");
}

function updatePairButton() {
  $("pair").disabled = !/^\d{6}$/.test(pinValue());
}

function fillFrom(index, digits) {
  for (let i = 0; i < digits.length && index + i < boxes.length; i++) {
    boxes[index + i].value = digits[i];
  }
  const next = Math.min(index + digits.length, boxes.length - 1);
  boxes[next].focus();
  updatePairButton();
}

boxes.forEach((box, i) => {
  box.addEventListener("input", () => {
    const digits = box.value.replace(/\D/g, "");
    box.value = "";
    if (digits) fillFrom(i, digits);
    updatePairButton();
  });
  box.addEventListener("keydown", (e) => {
    if (e.key === "Backspace" && !box.value && i > 0) {
      boxes[i - 1].value = "";
      boxes[i - 1].focus();
      updatePairButton();
      e.preventDefault();
    } else if (e.key === "Enter" && !$("pair").disabled) {
      $("pair").click();
    }
  });
  box.addEventListener("paste", (e) => {
    const digits = (e.clipboardData.getData("text") || "").replace(/\D/g, "");
    if (digits) {
      e.preventDefault();
      fillFrom(i, digits);
    }
  });
});

$("pair").addEventListener("click", async () => {
  const pin = pinValue();
  const code = $("conn-input").value.trim() || null;
  $("pair").disabled = true;
  say(code ? "Connecting to the other device..." : "Looking for the other device on this network...");
  try {
    const name = await invoke("enter_code", { pin, code });
    boxes.forEach((b) => (b.value = ""));
    say(`Paired with ${name}.`);
  } catch (e) {
    say(String(e), true);
  } finally {
    updatePairButton();
  }
});

// ---- start ----

$("tab-show").addEventListener("click", () => tab(true));
$("tab-enter").addEventListener("click", () => {
  tab(false);
  boxes[0].focus();
});

listen("status", (event) => render(event.payload));
// The countdown ticks every second on its own event: only this line changes,
// so buttons in the lists keep their keyboard focus.
listen("pause_left", (event) => showPauseLeft(event.payload));
invoke("status").then(render).catch((e) => say(String(e), true));
