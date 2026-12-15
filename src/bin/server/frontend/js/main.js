// @ts-check
// Entry point: every module registers itself on import; init.js runs the
// startup wiring last.
import "./backend.js";
import "./servers.js";
import "./server.js";
import "./native-device.js";
import "./init.js";
import "./chrome.js";
import "./touch.js";
