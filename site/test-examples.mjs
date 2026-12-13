import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import { mkdtempSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { examples, recovery } from './examples.mjs'

const temp = () => mkdtempSync(join(tmpdir(), 'forgedb-site-'))
const [rust, , , fql] = examples(ru => ru)
const cwd = temp()
const run = (program, args, input) => execFileSync(program, args, {cwd, input, encoding:'utf8'})

run('cargo', ['init','--name','forge_demo','--vcs','none'])
run('cargo', rust.install.split(' ').slice(1))
writeFileSync(join(cwd, 'src/main.rs'), rust.code)
run('cargo', ['run', '--quiet'])

const cli = run('forgedb', ['shell','./fql'], fql.code + '\n')
assert.match(cli, /Ada/)
assert.match(cli, /Linus/)
for (const [i, expected] of ['pending', 'paid', ''].entries()) {
  const work = temp()
  let out
  for (const command of recovery(i).split('\n')) {
    out = execFileSync('forgedb', command.split(' ').slice(1), {cwd:work,encoding:'utf8'})
  }
  assert.equal(out.trim(), expected)
}
console.log('Rust, FQL and three PITR recovery examples passed')
