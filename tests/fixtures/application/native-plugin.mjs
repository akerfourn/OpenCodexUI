import { appendFileSync } from "node:fs";
import { join } from "node:path";

const localMarket = "/fixture/.agents/plugins/marketplace.json";
const connector = { id: "fixture-app", name: "Fixture connector", description: null, installUrl: null };

/** Supplies an isolated deterministic marketplace over the app-server wire. */
export function pluginFixture(directory, options) {
  const installed = new Set(["ready"]);
  return function handle(frame, send) {
    if (!frame.method?.startsWith("plugin/")) return false;
    const config = options();
    if (!directory || !config) return false;

    const params = frame.params ?? {};
    appendFileSync(join(directory, "plugin-requests.jsonl"), `${JSON.stringify({ method: frame.method, params })}\n`);
    const result = runPluginMethod(frame.method, params, installed, config);
    if (result === null) {
      send({ id: frame.id, error: { code: -32602, message: "Fixture plugin request rejected." } });
    } else {
      send({ id: frame.id, result });
    }
    return true;
  };
}

/** Returns the selected operation result while retaining each source's installation state. */
function runPluginMethod(method, params, installed, config) {
  const prefix = config.prefix ?? "fixture";
  const featured = summary(prefix, "gallery", "Fixture Gallery", "Utilities", installed);
  const ready = summary(prefix, "ready", "Fixture Ready", "Analytics", installed);
  const local = {
    ...summary(prefix, "local", "Écho fixture", "\uFEFF", installed),
    source: { type: "local", path: "/fixture/echo" },
    installPolicy: "INSTALLED_BY_DEFAULT",
    availability: "DISABLED_BY_ADMIN"
  };
  const official = { name: "fixture-market", interface: { displayName: "Fixture Marketplace" }, path: null };
  const loadErrors = [{ message: "Fixture partial marketplace failure." }];

  switch (method) {
    case "plugin/list": {
      const entries = Array.from({ length: 117 }, (_, index) => {
        const padded = String(index).padStart(3, "0");
        return summary(prefix, `other-${padded}`, `Other ${padded}`, "Utilities", installed);
      });
      return {
        featuredPluginIds: [featured.id],
        marketplaceLoadErrors: loadErrors,
        marketplaces: [
          { ...official, plugins: [ready, ...entries, featured] },
          { name: "fixture-local", interface: null, path: localMarket, plugins: [local] }
        ]
      };
    }
    case "plugin/installed":
      return { marketplaces: [{ ...official, plugins: [ready, featured].filter((plugin) => plugin.installed) }],
        marketplaceLoadErrors: loadErrors };
    case "plugin/search":
      return {
        data: [{ marketplaceName: official.name, marketplacePath: null, plugin: featured }],
        nextCursor: params.cursor === null ? "server-cursor" : null
      };
    case "plugin/read": {
      const selected = selectPlugin(params, featured, local);
      if (!selected) return null;
      return { plugin: {
        marketplaceName: selected === local ? "fixture-local" : official.name,
        marketplacePath: params.marketplacePath,
        summary: selected,
        description: "Fixture detail matches the source catalog.",
        skills: [{ name: "fixture-skill", description: "Fixture skill", enabled: true,
          interface: { displayName: "Fixture Skill", shortDescription: "Display hint" }, shortDescription: "Fallback" }],
        hooks: [{ key: "fixture-hook", eventName: "sessionStart", externalField: "ignored" }],
        apps: [connector],
        mcpServers: ["fixture-mcp"]
      } };
    }
    case "plugin/install":
      if (selectPlugin(params, featured, local) !== featured) return null;
      installed.add(featured.name);
      return { authPolicy: "ON_INSTALL", appsNeedingAuth: [connector] };
    case "plugin/uninstall":
      if (params.pluginId !== featured.id || !installed.has(featured.name)) return null;
      installed.delete(featured.name);
      return {};
    default:
      return null;
  }
}

/** Accepts the same mutually exclusive marketplace selectors on the wire. */
function selectPlugin(params, featured, local) {
  if (params.marketplacePath === localMarket && params.remoteMarketplaceName === null && params.pluginName === local.name) {
    return local;
  }
  if (params.marketplacePath === null && params.remoteMarketplaceName === "fixture-market" && params.pluginName === featured.name) {
    return featured;
  }
  return null;
}

/** Uses the Codex field names so backend mapping runs in both modes. */
function summary(prefix, name, displayName, category, installed) {
  return {
    id: `${prefix}:${name}`, name, source: { type: "remote" }, installed: installed.has(name), enabled: true,
    installPolicy: "AVAILABLE", availability: "AVAILABLE", authPolicy: "ON_USE", keywords: [name],
    interface: { displayName, category, capabilities: ["interactive"] }
  };
}
