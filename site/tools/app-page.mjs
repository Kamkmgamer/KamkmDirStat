// Assemble the demo from ui/ and the simulated data in stub.js.
// The optional tail runs after the demo's scripts.
import fs from 'node:fs';
import path from 'node:path';
import {fileURLToPath} from 'node:url';

const here = path.dirname(fileURLToPath(import.meta.url));
export const repo = path.resolve(here, '../..');
const ui = name => fs.readFileSync(path.join(repo, 'ui', name), 'utf8');
const stub = fs.readFileSync(path.join(here, 'stub.js'), 'utf8');
const BOOT = '<script id="boot">window.KAMKM_SETTINGS=null;</script>';

export function appPage({tail = '', title} = {}) {
  let page = ui('index.html').replace(/^\{\{([\w.]+)\}\}\n/gm, (_, name) => ui(name));
  if (!page.includes(BOOT)) throw new Error('ui/index.html no longer has the boot script this expects.');
  page = page.replace(BOOT, () => `${BOOT}<script>${stub}</script>`);
  if (title) page = page.replace(/<title>[^<]*<\/title>/, () => `<title>${title}</title>`);
  if (tail) page = page.replace(/<\/body>(\s*<\/html>\s*)$/, (_, end) => `<script>${tail}</script></body>${end}`);
  return page;
}
