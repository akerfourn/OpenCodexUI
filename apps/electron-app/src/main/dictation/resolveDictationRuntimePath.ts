import { createRequire } from "node:module";
import path from "node:path";

const libraryNames: Partial<Record<NodeJS.Platform, string>> = {
  win32: "onnxruntime.dll",
  darwin: "libonnxruntime.1.21.0.dylib",
  linux: "libonnxruntime.so.1.21.0"
};

/** Resolves the shared CPU library as a real file outside Electron's archive. */
export function resolveDictationRuntimePath(appPath: string): string | undefined {
  const resolveModule = createRequire(path.join(appPath, "package.json"));
  let manifest: string;
  try {
    manifest = resolveModule.resolve("onnxruntime-node/package.json");
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "MODULE_NOT_FOUND") return undefined;
    throw error;
  }
  const library = libraryNames[process.platform];
  if (library === undefined) return undefined;
  const packageDirectory = path.dirname(manifest).replace(/([\\/])app\.asar(?=[\\/])/u, "$1app.asar.unpacked");
  return path.join(packageDirectory, "bin", "napi-v3", process.platform, process.arch, library);
}
