import js from "@eslint/js";
import tseslint from "typescript-eslint";

export default tseslint.config(
  { ignores: ["dist/", "node_modules/"] },
  js.configs.recommended,
  ...tseslint.configs.strict,
  {
    rules: {
      // Data from the engine is rendered as text, never as markup.
      "no-restricted-properties": [
        "error",
        { property: "innerHTML", message: "use textContent; engine data is never markup" },
        { property: "outerHTML", message: "use textContent; engine data is never markup" },
      ],
      "no-restricted-syntax": [
        "error",
        { selector: "CallExpression[callee.property.name='insertAdjacentHTML']", message: "no HTML injection" },
      ],
      "no-console": "error",
    },
  },
);
