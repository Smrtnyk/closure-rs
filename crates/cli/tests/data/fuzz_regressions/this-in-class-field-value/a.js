class A { p1 = alert(0); p2 = this.p1; [this.zz]; ["x"] = this.p2; }
var v1 = alert(1), v2 = alert(2), v3 = alert(3), v4 = alert(4), v5 = alert(5), v6 = alert(6), v7 = alert(7);
alert(v1, v2, v3, v4, v5, v6, v7);
alert(v1, v2, v3, v4, v5, v6, v7);
alert(new A().p2);
