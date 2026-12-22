function f(l) { for (let x of x) { l(x); } }
function g(l) { for (const x in x.y) { l(x); } }
async function h(l) { for await (const x of l(x)) { l(x); } }
function i(l) { for (const y of (y = l)) {} for (const [a, b = a] of l) {} for (const z of l) { l(z); } }
