import path from 'node:path';
import { spawn } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { gatewayCommand } from '../service.mjs';

const ROOT = path.join(path.dirname(fileURLToPath(import.meta.url)), '..');

/** Starts the gateway under test: proxy.mjs, or the Rust build that LLM_SWITCHER_GATEWAY_BIN names. */
export function spawnGateway(args, options, root = ROOT) {
  const [program, ...first] = gatewayCommand(root);
  return spawn(program, [...first, ...args], options);
}

const [program, first] = gatewayCommand(ROOT);
export const runsRust = first === 'gateway';
export const gatewayProgram = program;
