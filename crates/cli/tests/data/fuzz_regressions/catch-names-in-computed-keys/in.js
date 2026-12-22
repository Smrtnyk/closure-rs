class A {
  m() { try { f(); } catch { g(); } }
  [(() => { try { f(); } catch { g(); } return "x"; })()]() {}
}
