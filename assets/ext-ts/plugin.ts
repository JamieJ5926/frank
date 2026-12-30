import * as piAi from "./pi-ai.ts";
import * as piCodingAgent from "./pi-coding-agent.ts";

// Each pi package specifier is a virtual module whose exports are the shim beside this file.
// A named import the shim lacks fails the importing module's link.
export function piShimPlugin(): BunPlugin {
	return {
		name: "frank-pi-shims",
		setup(build) {
			build.module("@earendil-works/pi-ai", () => ({ exports: piAi, loader: "object" }));
			build.module("@earendil-works/pi-coding-agent", () => ({ exports: piCodingAgent, loader: "object" }));
		},
	};
}
