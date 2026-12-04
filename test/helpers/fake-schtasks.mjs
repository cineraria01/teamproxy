// A stand-in for schtasks.exe (src/win32.js runs it with node when TEAMPROXY_WIN_SCHTASKS points here, under
// node --test only). Tasks are files <FAKE_SCHTASKS_DIR>/tasks/<name>.xml; every call is appended to calls.log.
// FAKE_SCHTASKS_DENY=1 makes /Create fail like a missing right does; FAKE_SCHTASKS_MAXCOUNT=n refuses a task XML whose
// RestartOnFailure Count is above n.
import { appendFileSync, copyFileSync, existsSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';

const dir = process.env.FAKE_SCHTASKS_DIR;
const args = process.argv.slice(2);
appendFileSync(join(dir, 'calls.log'), `${JSON.stringify(args)}\n`);
const name = args[args.indexOf('/TN') + 1];
const file = join(dir, 'tasks', `${name}.xml`);
const verb = args[0];
if (verb === '/Query') {
  if (!existsSync(file)) { console.error(`ERROR: The system cannot find the file specified.`); process.exit(1); }
  if (args.includes('/XML')) process.stdout.write(readFileSync(file));
} else if (verb === '/Create') {
  if (process.env.FAKE_SCHTASKS_DENY === '1') { console.error('ERROR: Access is denied.'); process.exit(1); }
  const xml = readFileSync(args[args.indexOf('/XML') + 1]).toString('utf16le');
  const count = Number(xml.match(/<Count>(\d+)<\/Count>/)?.[1]);
  if (process.env.FAKE_SCHTASKS_MAXCOUNT && count > Number(process.env.FAKE_SCHTASKS_MAXCOUNT)) {
    console.error('ERROR: The task XML contains a value which is incorrectly formatted or out of range.');
    process.exit(1);
  }
  mkdirSync(join(dir, 'tasks'), { recursive: true });
  copyFileSync(args[args.indexOf('/XML') + 1], file);
  console.log(`SUCCESS: The scheduled task "${name}" has successfully been created.`);
} else if (verb === '/Run' || verb === '/End') {
  if (!existsSync(file)) process.exit(1);
} else if (verb === '/Change' && (args.includes('/Disable') || args.includes('/Enable'))) {
  // Like Task Scheduler: Settings/Enabled flips, the task stays (and /Query still finds it). Encoding kept.
  if (!existsSync(file)) { console.error(`ERROR: The system cannot find the file specified.`); process.exit(1); }
  const raw = readFileSync(file);
  const bom = raw[0] === 0xff && raw[1] === 0xfe;
  const xml = bom ? raw.subarray(2).toString('utf16le') : raw.toString('utf8');
  const next = xml.replace(/(<Settings>[\s\S]*?<Enabled>)\s*(true|false)\s*(<\/Enabled>)/, `$1${args.includes('/Enable')}$3`);
  writeFileSync(file, bom ? Buffer.concat([raw.subarray(0, 2), Buffer.from(next, 'utf16le')]) : next);
  console.log(`SUCCESS: The parameters of scheduled task "${name}" have been changed.`);
} else {
  process.exit(1);
}
