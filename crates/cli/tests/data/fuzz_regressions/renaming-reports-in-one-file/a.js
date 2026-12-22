window["f"] = function(first) { this.prop = { long: first }; return this.prop.long; };
function Local() { this.member = 1; }
window["g"] = new Local().member + Local;
