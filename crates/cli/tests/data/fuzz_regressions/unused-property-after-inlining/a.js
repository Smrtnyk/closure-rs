/** @constructor */ function C(p) { this.P0 = "s"; p[this.P0] = 1; }
alert(new C(1));
/** @constructor */ function D(p) { this.P1 = "t"; ({[this.P1]: p} = p); alert(p); }
alert(new D(2));
