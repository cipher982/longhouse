// Same as playwright-store-auto.mjs, for scripts that drive WebKit:
//   import { webkit } from "../playwright-store-auto-webkit.mjs";
import { ensureBrowsersSync, loadPlaywright } from "./playwright-store.mjs";

ensureBrowsersSync(["webkit"]);

export const { webkit } = loadPlaywright();
