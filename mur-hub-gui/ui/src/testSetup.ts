// jsdom has no ResizeObserver. A test that needs sizes brings its own.
globalThis.ResizeObserver ??= class {
  observe() {}
  unobserve() {}
  disconnect() {}
};
