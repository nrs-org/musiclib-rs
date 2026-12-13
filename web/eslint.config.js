import globals from "globals";
export default [{
  files: ["js/**/*.js"],
  languageOptions: { ecmaVersion: 2023, sourceType: "module", globals: { ...globals.browser, d3: "readonly" } },
  rules: { "no-undef": "error", "no-unused-vars": ["warn", { args: "none" }], "no-use-before-define": ["error", { functions: false, classes: false, variables: false }] },
}];
