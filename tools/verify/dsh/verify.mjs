// Compile ONLY verified source bytes. Do not install upstream dependencies or start the executors.
import { createHash } from 'node:crypto'
import { execFileSync } from 'node:child_process'
import { realpathSync, readFileSync, writeFileSync, mkdirSync, mkdtempSync, rmSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { tmpdir } from 'node:os'
import ts from 'typescript'

const root = process.argv[2]
if (!root) throw new Error('Expected a local directory containing harness/ and superagent/')
const pins = JSON.parse(readFileSync(new URL('pins.json', import.meta.url), 'utf8'))
const temp = realpathSync(mkdtempSync(join(tmpdir(), 'dsh-contract-')))
try {
  writeFileSync(join(temp, 'package.json'), '{"type":"module"}')
  for (const [repo, pin] of Object.entries(pins)) {
    for (const [path, digest] of Object.entries(pin.files)) {
      const bytes = readFileSync(join(root, repo, path))
      if (createHash('sha256').update(bytes).digest('hex') !== digest) {
        throw new Error('Unexpected upstream content: ' + repo + '/' + path)
      }
      const target = join(temp, repo, path.replace(/\.ts$/, '.js'))
      mkdirSync(dirname(target), { recursive: true })
      if (path === 'LICENSE') {
        writeFileSync(target, bytes)
        continue
      }
      const result = ts.transpileModule(bytes.toString('utf8'), {
        compilerOptions: { module: ts.ModuleKind.ESNext, target: ts.ScriptTarget.ES2022,
          rewriteRelativeImportExtensions: true },
        fileName: path, reportDiagnostics: true,
      })
      if (result.diagnostics?.length) throw new Error('Compilation failed: ' + path)
      writeFileSync(target, result.outputText)
    }
    console.log(repo, pin.sha, 'verified', Object.keys(pin.files).length, 'files')
  }
  writeFileSync(join(temp, 'cases.mjs'), readFileSync(new URL('cases.mjs', import.meta.url)))
  execFileSync(process.execPath, ['--permission', '--allow-fs-read=' + temp, 'cases.mjs'], {
    cwd: temp, env: {}, timeout: 15000, stdio: ['ignore', 'inherit', 'inherit'],
  })
} finally {
  rmSync(temp, { recursive: true, force: true })
}
