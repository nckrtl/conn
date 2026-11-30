import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

const port = Number(process.env.PORT ?? 5190);

export default defineConfig({
  // Conn serves `entry` from the panel folder, so built asset URLs must be relative.
  base: "./",
  plugins: [react()],
  resolve: {
    alias: {
      "@conn/panel-sdk/react": new URL("./src/sdk/react.ts", import.meta.url).pathname,
      "@conn/panel-sdk": new URL("./src/sdk/index.ts", import.meta.url).pathname,
      "@": new URL("./src", import.meta.url).pathname,
    },
  },
  server: {
    // Conn embeds dev servers only on loopback (`devUrl` rules in panels/addons.rs).
    host: process.env.HOST ?? "127.0.0.1",
    port,
    strictPort: true,
  },
  build: {
    outDir: "dist",
    sourcemap: false,
  },
});
