function init(opts = {}) { var total = 1; return opts[total]; }
function other() { var bb = 2; { let cc = 1; var dd = cc; } return bb; }
var cb = (x = total) => x;
var g = (a = bb) => a;
var h = (a = cc) => a;
var i = (a = dd) => a;
