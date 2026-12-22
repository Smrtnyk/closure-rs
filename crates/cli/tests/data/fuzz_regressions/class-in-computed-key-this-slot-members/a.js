var x;
class A {
  [(class {
    static a = (class extends (this) {
      static [this.a.b] = this.a.c;
      static b = this.a;
    });
    static c = (class extends (this.a) {
      static [this.c.d] = 1;
      static { this.e = this.a; }
    });
  })];
  static [(class N {
    static a = (class extends (this) {
      static m() { return this.a.b; }
      get [this.a.b]() { return super.a; }
    });
  })] = x;
}
