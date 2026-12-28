// The interceptor under test: the Node one, or the binary that LLM_SWITCHER_BLINDFOLD_BIN names.
// The same assertions then run against both builds.
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
export const BINARY = process.env.LLM_SWITCHER_BLINDFOLD_BIN || null;
export const INTERCEPTOR_COMMAND = BINARY || process.execPath;
export const INTERCEPTOR_ARGS = BINARY ? ['blindfold'] : [path.join(ROOT, 'blindfold', 'blindfold.mjs')];
