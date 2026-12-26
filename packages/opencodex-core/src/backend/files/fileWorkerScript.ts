/**
 * Source-portable Node helper. The same program runs in a local worker or through
 * the source's process API. Input is JSON data, never interpolated into code.
 * Symlinks require workspace-scoped grants outside the selected root.
 * Hash comparison is optimistic:
 * filesystems do not expose a portable compare-and-rename against other tools.
 */
import { fileMutationScript } from "./fileMutationScript.js";
import { workspaceDiskUsageScript } from "./workspaceDiskUsageScript.js";
import { workspaceChangesScript } from "./workspaceChangesScript.js";
import { primaryWorkspaceMoveScript } from "./primaryWorkspaceMoveScript.js";
import { filePreviewScript } from "./filePreviewScript.js";
import { chatVisualizationScript } from "./chatVisualizationScript.js";

export const fileWorkerScript = String.raw`
const fs = require('node:fs/promises');
const constants = require('node:fs').constants;
const path = require('node:path');
const crypto = require('node:crypto');
const { parentPort, workerData } = require('node:worker_threads');
const MAX_BYTES = 2 * 1024 * 1024;
const MAX_IMAGE_BYTES = 10 * 1024 * 1024;

/** Creates a structured filesystem failure. */
function fail(code, message) {
  throw Object.assign(new Error(message), { fileCode: code });
}

/** Tests containment using the source OS path rules, not host-side heuristics. */
function contains(root, full) {
  const distance = path.relative(root, full);
  return distance !== '..' && !distance.startsWith('..' + path.sep) && !path.isAbsolute(distance);
}

/** Resolves paths, checking each external link before reading any target contents. */
async function resolveTarget(target, permissions = [], inspectLink = false) {
  const relative = target.path;
  if (typeof relative !== 'string' || relative.includes('\\') || relative.includes('\0') ||
      relative.startsWith('/') || relative.includes(':') ||
      relative.split('/').some(part => part === '..' || part === '.')) {
    fail('invalidPath', 'Expected a workspace-relative path.');
  }
  const root = await fs.realpath(target.workspacePath);
  let full = root;
  let readOnly = false;
  let linkAccess;
  const ancestors = new Set([root]);
  const parts = relative.split('/').filter(Boolean);
  for (const [index, part] of parts.entries()) {
    const next = path.join(full, part);
    const metadata = await fs.lstat(next);
    full = await fs.realpath(next);
    if (ancestors.has(full)) fail('symlink', 'Symbolic link points to an ancestor directory.');
    ancestors.add(full);
    const external = !contains(root, full);
    if (metadata.isSymbolicLink()) {
      let access = 'readWrite';
      if (external) {
        const grant = permissions.find(item => item.destination === full);
        access = grant?.access || 'denied';
      }
      if (readOnly && access === 'readWrite') access = 'readOnly';
      linkAccess = { destination: full, external, access };
      if (access === 'denied' && !(inspectLink && index === parts.length - 1)) {
        fail('accessDenied', 'Access to this external symbolic link has not been authorized.');
      }
      readOnly ||= access !== 'readWrite';
    } else {
      linkAccess = undefined;
    }
  }
  return { full, root, readOnly, linkAccess };
}

/** Inspects a final link only; parent paths still require normal authorization. */
async function inspectAccess(target, permissions) {
  const resolved = await resolveTarget(target, permissions, true);
  if (!resolved.linkAccess) fail('invalidPath', 'The selected entry is no longer a symbolic link.');
  return resolved;
}

${fileMutationScript}
${workspaceDiskUsageScript}
${workspaceChangesScript}
${primaryWorkspaceMoveScript}
${filePreviewScript}
${chatVisualizationScript}

/** Recognizes supported image headers; filenames alone never turn arbitrary bytes into images. */
function imageMimeType(header, full) {
  const hex = header.subarray(0, 12).toString('hex');
  if (hex.startsWith('89504e470d0a1a0a')) return 'image/png';
  if (hex.startsWith('ffd8ff')) return 'image/jpeg';
  const text = header.toString('utf8');
  if (text.startsWith('GIF87a') || text.startsWith('GIF89a')) return 'image/gif';
  if (text.startsWith('RIFF') && text.slice(8, 12) === 'WEBP') return 'image/webp';
  if (hex.startsWith('424d')) return 'image/bmp';
  if (hex.startsWith('00000100')) return 'image/x-icon';
  if (text.slice(4, 8) === 'ftyp' && ['avif', 'avis'].includes(text.slice(8, 12))) return 'image/avif';
  if (path.extname(full).toLowerCase() === '.svg' &&
      /^\uFEFF?\s*(?:<\?xml[\s\S]*?\?>\s*|<!--[\s\S]*?-->\s*)*<svg(?:\s|>)/.test(text)) {
    return 'image/svg+xml';
  }
  return null;
}

/** Reads bounded text, image or PDF bytes, including when a file grows while reading. */
async function readSnapshot(full, root, policyReadOnly = false, previewImages = false, previewPdf = false, previewAudio = false) {
  const handle = await fs.open(full, constants.O_RDONLY | (constants.O_NOFOLLOW || 0));
  try {
    const before = await handle.stat({ bigint: true });
    if (!before.isFile()) fail('binary', 'Only regular files can be opened.');
    const header = Buffer.alloc(4096);
    const first = await handle.read(header, 0, header.length, null);
    const mimeType = previewImages ? imageMimeType(header.subarray(0, first.bytesRead), full) : null;
    const audioType = audioMimeType(header.subarray(0, first.bytesRead), full);
    if (audioType !== null && !previewAudio) fail('binary', 'Audio files are read-only previews.');
    const isPdf = path.extname(full).toLowerCase() === '.pdf' ||
      header.subarray(0, Math.min(first.bytesRead, 5)).equals(Buffer.from('%PDF-'));
    if (isPdf && !previewPdf) fail('binary', 'PDF documents are read-only previews.');
    let limit = MAX_BYTES;
    let limitMessage = 'Maximum supported text size: 2 MiB.';
    if (isPdf || mimeType !== null || audioType !== null) {
      limit = MAX_IMAGE_BYTES;
      limitMessage = 'Maximum supported media size: 10 MiB.';
    }
    if (before.size > BigInt(limit)) fail('tooLarge', limitMessage);
    const bytes = Buffer.alloc(limit + 1);
    header.copy(bytes, 0, 0, first.bytesRead);
    let length = first.bytesRead;
    while (length < bytes.length) {
      const next = await handle.read(bytes, length, bytes.length - length, null);
      if (next.bytesRead === 0) break;
      length += next.bytesRead;
    }
    if (length > limit) fail('tooLarge', limitMessage);
    const after = await handle.stat({ bigint: true });
    if (before.mtimeNs !== after.mtimeNs || before.size !== after.size) {
      fail('conflict', 'File changed while being read; retry.');
    }
    const data = bytes.subarray(0, length);
    const revision = crypto.createHash('sha256').update(root).update(full)
      .update(String(after.dev) + ':' + String(after.ino) + ':' + String(after.mtimeNs))
      .update(data).digest('hex');
    if (isPdf) return { kind: 'pdf', dataBase64: data.toString('base64'),
      byteLength: length, revision, readOnly: true };
    if (audioType !== null) return { kind: 'audio', dataUrl: 'data:' + audioType + ';base64,' + data.toString('base64'),
      mimeType: audioType, byteLength: length, revision, readOnly: true };
    if (mimeType !== null) {
      return { kind: 'image', dataUrl: 'data:' + mimeType + ';base64,' + data.toString('base64'),
        mimeType, byteLength: length, revision, readOnly: true };
    }
    if (data.includes(0)) fail('binary', 'Binary or UTF-16 files are not supported.');
    let content;
    try { content = new TextDecoder('utf-8', { fatal: true, ignoreBOM: true }).decode(data); }
    catch { fail('encoding', 'Only valid UTF-8 text is editable.'); }
    if (/[\x01-\x08\x0b\x0e-\x1f]/.test(content)) fail('binary', 'Binary content is not supported.');
    const bom = content.startsWith('\uFEFF');
    if (bom) content = content.slice(1);
    const crlf = content.includes('\r\n');
    const remainder = content.replaceAll('\r\n', '');
    const mixed = remainder.includes('\r') || (crlf && remainder.includes('\n'));
    let writable = (Number(after.mode) & 0o222) !== 0;
    try { await fs.access(full, constants.W_OK); } catch { writable = false; }
    return { content, revision, bom, eol: mixed ? 'mixed' : crlf ? 'crlf' : 'lf',
      readOnly: policyReadOnly || !writable || mixed, mode: Number(after.mode), uid: Number(after.uid), gid: Number(after.gid) };
  } finally { await handle.close(); }
}

/** Describes links without traversing their children or hiding broken targets. */
async function describeEntry(item, request, full) {
  if (!item.isSymbolicLink()) {
    return { name: item.name, kind: item.isDirectory() ? 'directory' : item.isFile() ? 'file' : 'other' };
  }
  const entry = { name: item.name, kind: 'symlink' };
  try {
    entry.linkTarget = await fs.readlink(path.join(full, item.name));
    const relative = [request.target.path, item.name].filter(Boolean).join('/');
    const resolved = await inspectAccess({ ...request.target, path: relative }, request.permissions);
    entry.linkAccess = resolved.linkAccess;
    if (resolved.linkAccess.access === 'denied') entry.linkError = 'accessDenied';
    const metadata = await fs.stat(resolved.full);
    entry.kind = metadata.isDirectory() ? 'directory' : metadata.isFile() ? 'file' : 'other';
  } catch (error) {
    entry.linkError = error.fileCode || (error.code === 'ELOOP' ? 'symlink' : 'inaccessible');
  }
  return entry;
}

/** Performs one bounded list/read/check/save operation. */
async function execute(request) {
  if (request.type === 'workspaceChanges') {
    return await measureWorkspaceChanges(request.target.workspacePath, request.paths);
  }
  if (request.type === 'primaryDirectory') return await primaryDirectoryOperation(request);
  if (request.type === 'workspaceDiskUsage') {
    return await measureWorkspaceDiskUsage(request.target.workspacePath);
  }
  if (request.type === 'chatVisualizations.resolve') {
    return await resolveChatVisualization(request);
  }
  if (request.type === 'images.read') {
    if (typeof request.path !== 'string' || request.path.length === 0 || request.path.includes('\0')) {
      fail('invalidPath', 'An image path is required.');
    }
    if (!path.isAbsolute(request.path) && !request.projectPath) {
      fail('invalidPath', 'Relative images require a project path.');
    }
    const full = await fs.realpath(path.resolve(request.projectPath || process.cwd(), request.path));
    const snapshot = await readSnapshot(full, path.dirname(full), true, true);
    if (snapshot.kind !== 'image') fail('unsupported', 'Only image files can be previewed.');
    return snapshot;
  }
  if (['workspaceFiles.copy', 'workspaceFiles.rename', 'workspaceFiles.delete'].includes(request.type)) {
    return await mutateEntry(request);
  }
  if (request.type === 'workspaceFiles.linkAccess') {
    return (await inspectAccess(request.target, request.permissions)).linkAccess;
  }
  const { full, root, readOnly } = await resolveTarget(request.target, request.permissions);
  if (request.type === 'workspaceFiles.previewAsset') return await readPreviewAsset(full);
  if (request.type === 'workspaceFiles.save' && readOnly) fail('readOnly', 'External access is read-only.');
  if (request.type === 'workspaceFiles.stat') {
    const metadata = await fs.stat(full);
    let writable = (metadata.mode & 0o222) !== 0;
    try { await fs.access(full, constants.W_OK); } catch { writable = false; }
    return { kind: metadata.isDirectory() ? 'directory' : metadata.isFile() ? 'file' : 'other',
      readOnly: readOnly || !writable };
  }
  if (request.type === 'workspaceFiles.list') {
    const directory = await fs.opendir(full);
    const entries = [];
    for await (const item of directory) {
      if (entries.length >= 10000) fail('tooLarge', 'Directory contains more than 10,000 entries.');
      entries.push(await describeEntry(item, request, full));
    }
    entries.sort((a, b) => Number(b.kind === 'directory') - Number(a.kind === 'directory') ||
      (a.name < b.name ? -1 : a.name > b.name ? 1 : 0));
    return entries;
  }
  const previewImages = request.type !== 'workspaceFiles.save' && request.previewImages === true;
  const previewPdf = request.type !== 'workspaceFiles.save' && request.previewPdf === true;
  const previewAudio = request.type !== 'workspaceFiles.save' && request.previewAudio === true;
  const current = await readSnapshot(full, root, readOnly, previewImages, previewPdf, previewAudio);
  if (request.type === 'workspaceFiles.check') return current.revision === request.revision;
  if (request.type === 'workspaceFiles.read') return current;
  if (request.type !== 'workspaceFiles.save') fail('invalidPath', 'Unknown file operation.');
  if (current.revision !== request.revision) fail('conflict', 'The file changed on disk. Reload before saving.');
  if (current.readOnly) fail('readOnly', 'File is read-only or has mixed line endings.');
  if (request.bom !== current.bom || typeof request.content !== 'string') {
    fail('encoding', 'The original file encoding must be preserved.');
  }
  const content = request.content.replace(/\r\n|\r|\n/g, current.eol === 'crlf' ? '\r\n' : '\n');
  const data = Buffer.from((current.bom ? '\uFEFF' : '') + content, 'utf8');
  if (data.length > MAX_BYTES) fail('tooLarge', 'Maximum supported size: 2 MiB.');
  const temporary = path.join(path.dirname(full), '.opencodex-save-' + crypto.randomUUID());
  try {
    const handle = await fs.open(temporary, 'wx', current.mode & 0o777);
    try {
      await handle.writeFile(data);
      if (process.platform !== 'win32') {
        const metadata = await handle.stat();
        if (metadata.uid !== current.uid || metadata.gid !== current.gid) {
          await handle.chown(current.uid, current.gid);
        }
        await handle.chmod(current.mode & 0o777);
      }
      await handle.sync();
    } finally { await handle.close(); }
    const latestTarget = await resolveTarget(request.target, request.permissions);
    if (latestTarget.full !== full || latestTarget.root !== root ||
        (await readSnapshot(full, root, readOnly)).revision !== current.revision) {
      fail('conflict', 'File changed before the save could complete.');
    }
    await fs.rename(temporary, full);
    return await readSnapshot(full, root, readOnly);
  } finally { await fs.rm(temporary, { force: true }); }
}

/** Serializes expected and native failures without disclosing file contents. */
async function respond(request) {
  try { return { ok: true, value: await execute(request) }; }
  catch (error) {
    // Optional previews may outlive temporary files; keep absence distinct from source failures.
    const optionalPreview = request.type === 'images.read' || request.type === 'chatVisualizations.resolve' ||
      (request.type === 'workspaceFiles.read' && request.previewImages === true);
    if (optionalPreview && (error.code === 'ENOENT' || error.code === 'ENOTDIR')) {
      return { ok: false, code: 'notFound', details: error.message };
    }
    return { ok: false, code: error.fileCode || (error.code === 'ELOOP' ? 'symlink' : 'inaccessible'), details: error.message };
  }
}

if (parentPort) {
  respond(workerData).then(result => parentPort.postMessage(result));
} else {
  let input = '';
  process.stdin.setEncoding('utf8');
  process.stdin.on('data', chunk => {
    input += chunk;
    if (input.length > MAX_BYTES * 8) process.exit(1);
  });
  process.stdin.on('end', async () => {
    try { process.stdout.write(JSON.stringify(await respond(JSON.parse(input)))); }
    catch (error) { process.stderr.write(String(error)); process.exitCode = 1; }
  });
}
`;
