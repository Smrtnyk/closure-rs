class A { [this.x] = 1; }
class B { static [this.y]; [this.z]; [(() => this.w)()] = this.v; }
window["f"] = class { [this.u] = 1; [this.t]() {} };
