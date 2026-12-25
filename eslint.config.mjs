// ESLint flat config for the Lumen browser client (`web/`).
//
// Scope note: this lints *only* the browser client and its Node tests. The
// Rust workspace has its own clippy configuration; nothing here applies to it.
//
// Philosophy: catch real bugs (unused/undefined variables, accidental globals,
// unreachable code, bad comparisons) without fighting the existing hand-written
// style. No formatter is enforced — `web/` ships as plain ES modules with no
// build step, and review readability matters more than byte-uniformity here.

import js from '@eslint/js';
import globals from 'globals';

export default [
  // Ignore generated/vendored content. There is none today, but keep the guard
  // so a stray `node_modules` inside web/ can never be linted.
  { ignores: ['**/node_modules/**', 'web/node_modules/**'] },

  js.configs.recommended,

  // Browser client code (`web/**/*.mjs`, plus the service worker).
  {
    files: ['web/**/*.mjs', 'web/sw.js'],
    languageOptions: {
      ecmaVersion: 2024,
      sourceType: 'module',
      globals: {
        ...globals.browser,
        // Service-worker-specific global (sw.js); harmless to also define for
        // browser files — it is only referenced inside the SW itself.
        self: 'readonly',
      },
    },
    rules: {
      // ── Bug catchers worth the noise ────────────────────────────────────
      'no-unused-vars': ['error', {
        args: 'after-used',
        argsIgnorePattern: '^_',
        caughtErrorsIgnorePattern: '^_',
        varsIgnorePattern: '^_',
      }],
      'no-undef': 'error',
      // console.* is the sanctioned output channel here: lumen-debug.mjs is a
      // hand-rolled logger on top of console, and call sites that log directly
      // are deliberate (debug traces, last-resort warnings). Don't fight it.
      eqeqeq: ['error', 'smart'], // `x == null` stays allowed; everything else strict
      'prefer-const': 'error',
      'no-var': 'error',
      'no-shadow': 'error',
      'no-param-reassign': ['error', { props: false }],

      // ── Style guards that match how web/ is actually written ────────────
      curly: ['error', 'multi-line'], // single-line `if (x) return;` stays legal
      'default-case-last': 'error',
      'object-shorthand': ['error', 'properties'],

      // Private class fields (`#state`) are idiomatic throughout web/; the
      // base recommended set does not complain, but be explicit that this is
      // intentional and stable (ES2022).
      'no-restricted-syntax': ['error', {
        selector: 'TSEnumDeclaration',
        message: 'TypeScript syntax does not apply in web/.',
      }],
    },
  },

  // Node-side code (`tests/**/*.mjs`, `scripts/*.mjs`). They run under Node,
  // so browser globals are absent unless explicitly stubbed.
  {
    files: ['tests/**/*.mjs', 'scripts/**/*.mjs'],
    languageOptions: {
      ecmaVersion: 2024,
      sourceType: 'module',
      globals: globals.node,
    },
    rules: {
      'no-console': 'off', // tests print diagnostics freely; scripts report progress
    },
  },

  // Inline <script> blocks inside index.html are not parsed by ESLint; if we
  // ever extract that bootstrap code into a module (planned), it gets linted
  // automatically by the web/** rule above.
];
