// A document for the checks that need one. The sanitizer works on a DOM, and
// asks for `window` when it is first used. Import this before anything that
// reaches it.
import { JSDOM } from 'jsdom';

const { window } = new JSDOM('<!doctype html>');
globalThis.window = window;
globalThis.document = window.document;
