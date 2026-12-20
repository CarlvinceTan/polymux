// Tear 0.3.1 discovers the test before it starts --listen. The app serves the
// entire trial, including choices and checks. Never pass by running a stand-in.
import { host, test } from "@anomaly/tear/mbt";

function needsApp(): never {
  throw new Error("Run python3 tear/window.py to connect the DEBUG test copy");
}

export default test({
  id: "window",
  maxSteps: 1,
  hosts: { app: host({ open: needsApp, act: needsApp, observe: needsApp }) },
  choices: needsApp,
  act: needsApp,
  check: needsApp,
});
