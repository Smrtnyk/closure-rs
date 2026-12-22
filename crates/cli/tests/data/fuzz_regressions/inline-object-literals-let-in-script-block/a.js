if (window.x) { let cfg; window.get = () => cfg; window.init = function(v) { cfg = {x: v}; }; }
for (const y of window.ys) { let m; window.r(() => m.x); window.r(function() { m = {x: y}; }); }
class T { static { let s; window.s = () => s; window.t = () => { s = {x: 1}; }; } }
window.T = T;
