import { defineConfig } from "cf/config";

export default defineConfig({
  worker: {
    name: "dbfinch-site",
    compatibilityDate: "2026-12-01",
    domains: ["dbfinch.risanb.com"],
    assets: { notFoundHandling: "404-page" },
  },
});
