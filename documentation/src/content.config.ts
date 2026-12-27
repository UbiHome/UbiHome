import { defineCollection } from "astro:content";
import { docsLoader } from "@astrojs/starlight/loaders";
import { docsSchema } from "@astrojs/starlight/schema";
import { pageSiteGraphSchema } from "starlight-site-graph/schema";
import { starlightTagsExtension } from "starlight-tags/schema";

export const collections = {
	docs: defineCollection({
		loader: docsLoader(),
		schema: docsSchema({
			// Starlight only merges plain object schemas, so no `.and()` here.
			extend: starlightTagsExtension.extend(
				pageSiteGraphSchema.omit({ title: true, tags: true }).shape,
			),
		}),
	}),
};
