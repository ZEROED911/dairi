// Inspect additions since the release base. Compatibility identifiers in
// the base include platform API names and must remain linkable.
import {execFileSync} from 'node:child_process'
const diff=execFileSync('git',['diff','--no-color','--no-ext-diff','--unified=0','37fef14','--',
  'CHANGELOG.md','docs','apps','crates','launcher/src','launcher/src-tauri/src','shaders'],
  {encoding:'utf8',maxBuffer:32*1024*1024})
let file='',line=0
for(const row of diff.split('\n')){
  if(row.startsWith('+++ b/')){file=row.slice(6);continue}
  const range=/^@@ .*?\+(\d+)/.exec(row)
  if(range){line=Number(range[1]);continue}
  if(!row.startsWith('+'))continue
  if(/(?:[a-z]:[\\/]+(?:users|documents and settings)[\\/]+|\/(?:Users|home)\/[^/]+\/|\b(?:GTA\s*(?:VI|6)|Grand Theft Auto)\b|(?<!::)\b(?:Xbox|PlayStation)\b)/i.test(row)
     || /\bHeap(?:Summary|Walk)\s*\(/i.test(row)){
    console.error(file+' line '+line+' contains private path, restricted name or heap walk')
    process.exitCode=1
  }
  line++
}
