/** Resolves bindings supplied by the file worker in the owning source's filesystem. */
export const chatVisualizationScript = String.raw`
/** Resolves one HTML leaf of a Codex thread directory and reads it only for previews. */
async function resolveChatVisualization(request) {
  const { codexHome, date, threadId, path: reference } = request;
  if (typeof codexHome !== 'string' || !path.isAbsolute(codexHome) ||
      typeof date !== 'string' || !/^\d{4}\/\d{2}\/\d{2}$/.test(date) ||
      typeof threadId !== 'string' || !/^[0-9a-f]{8}-[0-9a-f]{4}-7[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i.test(threadId) ||
      typeof reference !== 'string' || /[\x00-\x1f\x7f]/.test(reference)) {
    fail('invalidPath', 'Expected a Codex thread visualization.');
  }

  const folder = 'visualizations/' + date + '/' + threadId.toLowerCase();
  const home = await fs.realpath(codexHome);
  let name = reference;
  if (path.isAbsolute(reference)) {
    const directory = path.dirname(reference);
    if (path.relative(path.join(codexHome, folder), directory) !== '' &&
        path.relative(path.join(home, folder), directory) !== '') {
      fail('invalidPath', 'The visualization does not belong to this thread.');
    }
    name = path.basename(reference);
  }
  if (!/^[^\\/:]+\.html$/i.test(name)) fail('invalidPath', 'Expected an HTML filename.');

  const relative = folder + '/' + name;
  const { root, full } = await resolveTarget({ workspacePath: codexHome, path: relative });
  if (root !== home || path.relative(path.join(root, relative), full) !== '') {
    fail('accessDenied', 'The visualization path changed or points outside its thread directory.');
  }
  if (!(await fs.lstat(full)).isFile()) fail('notFound', 'The visualization is not a regular file.');
  if (request.includeContent !== true) return { path: full };

  const snapshot = await readSnapshot(full, root, true);
  if (typeof snapshot.content !== 'string') fail('encoding', 'The visualization must contain HTML text.');
  if (Buffer.byteLength(snapshot.content, 'utf8') > 1024 * 1024) {
    fail('tooLarge', 'Maximum supported visualization size: 1 MiB.');
  }
  return { path: full, content: snapshot.content };
}
`;
