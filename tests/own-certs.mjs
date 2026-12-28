// Import it before state.mjs, which reads the folder of the certificates once, when it loads. Without
// it a test sees the certificates of this checkout, which exist only after a gateway made them.
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { buildCerts } from '../blindfold/certs.mjs';

const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'lsw-certs-'));
buildCerts(dir, ['api.anthropic.com', 'api.openai.com', 'chatgpt.com']);
process.env.LLM_SWITCHER_BLINDFOLD_CERTS = dir;
process.on('exit', () => fs.rmSync(dir, { recursive: true, force: true }));
