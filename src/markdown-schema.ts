import { defaultSchema } from "rehype-sanitize";

// Comment bodies render through rehype-sanitize with its default schema plus
// the app's own deep-link scheme so in-app `worktreeview://` links survive
// sanitization while dangerous schemes stay stripped. The constant lives in a
// plain .ts module so node --test (no JSX transform) can assert on the shipped
// security surface directly.
export const markdownSchema = {
  ...defaultSchema,
  protocols: {
    ...defaultSchema.protocols,
    href: [...(defaultSchema.protocols?.href ?? []), "worktreeview"],
  },
};
