// Prepara la landing con el instalador recién compilado y firmado:
//   node scripts/publicar.mjs "Novedades en una frase"
// Copia el instalador, escribe actualizaciones/latest.json (lo que consulta la
// app) y pone la versión en la landing y el README. No sube ni despliega nada.
import { copyFileSync, existsSync, mkdirSync, readFileSync, readdirSync, rmSync, statSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = join(dirname(fileURLToPath(import.meta.url)), '..');
const site = 'https://landing-nu-three-87.vercel.app';
const notes = process.argv[2]?.trim();
if (!notes) throw new Error('Falta la frase de novedades.');

const { version } = JSON.parse(readFileSync(join(root, 'src-tauri/tauri.conf.json'), 'utf8'));
const name = `DataSybil_${version}_x64-setup.exe`;
const built = join(root, 'src-tauri/target/release/bundle/nsis', name);
if (!existsSync(built) || !existsSync(`${built}.sig`)) {
  throw new Error(`Falta ${name} o su firma. Compila con --config src-tauri/tauri.release.json y la clave de firma.`);
}
if (statSync(`${built}.sig`).mtimeMs < statSync(built).mtimeMs) {
  throw new Error('La firma es más antigua que el instalador: vuelve a compilar.');
}

const downloads = join(root, 'landing/public/descargas');
for (const old of readdirSync(downloads)) {
  if (/^DataSybil_.*-setup\.exe$/.test(old) && old !== name) rmSync(join(downloads, old));
}
copyFileSync(built, join(downloads, name));

const updates = join(root, 'landing/public/actualizaciones');
mkdirSync(updates, { recursive: true });
const latest = {
  version,
  notes,
  pub_date: new Date().toISOString(),
  platforms: {
    'windows-x86_64': { signature: readFileSync(`${built}.sig`, 'utf8').trim(), url: `${site}/descargas/${name}` },
  },
};
writeFileSync(join(updates, 'latest.json'), `${JSON.stringify(latest, null, 2)}\n`);

for (const file of ['README.md', 'landing/src/App.tsx']) {
  const path = join(root, file);
  const text = readFileSync(path, 'utf8');
  writeFileSync(
    path,
    text
      .replace(/DataSybil_\d+\.\d+\.\d+_x64-setup/g, `DataSybil_${version}_x64-setup`)
      .replace(/^(\s*)v\d+\.\d+\.\d+(\r?)$/m, `$1v${version}$2`)
  );
}
console.log(`Landing lista con ${name}.`);
