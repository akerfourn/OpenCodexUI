import { fileURLToPath } from "node:url";
import { defineConfig } from "vite";

export default defineConfig({
  define: {
    "process.env.NODE_ENV": JSON.stringify("production")
  },
  build: {
    lib: {
      entry: fileURLToPath(new URL("./reader-markdown.ts", import.meta.url)),
      formats: ["es"],
      fileName: () => "reader-format.js"
    },
    emptyOutDir: false,
    outDir: "output/remote-web"
  }
});
