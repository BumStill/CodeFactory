// SPDX-License-Identifier: Apache-2.0
// The small icons from the approved task workspace, in their original 24 unit grid.
const strokes = {
  plus:"M5 12h14M12 5v14",
  panel:"M3 4h18v16H3zM15 4v16",
  task:"M3 6l2 2 4-5M12 6h9M3 15l2 2 4-5M12 15h9",
  more:"M4 12h.1m7.9 0h.1m7.9 0h.1",
  copy:"M8 8h12v12H8zM5 16H3V3h13v2",
  folder:"M3 6Q3 4 5 4h5l2 3h7q2 0 2 2v9q0 2-2 2H5q-2 0-2-2z",
  search:"M16 16l5 5M17 10a7 7 0 1 1-14 0 7 7 0 1 1 14 0",
  gear:"M10 2h4l.6 2.6 2 .9 2.5-1.1 2 3.4-1.9 1.9.2 2.3-.2 2.3 1.9 1.9-2 3.4-2.5-1.1-2 .9L14 22h-4l-.6-2.6-2-.9-2.5 1.1-2-3.4 1.9-1.9-.2-2.3.2-2.3-1.9-1.9 2-3.4 2.5 1.1 2-.9zM15.4 12a3.4 3.4 0 1 1-6.8 0 3.4 3.4 0 1 1 6.8 0",
  shield:"M12 2 4 5v6q0 7 8 11 8-4 8-11V5zM8 12l3 3 5-6",
  up:"M12 19V5m-6 6 6-6 6 6",
};
export function PmIcon({name, size}:{name:keyof typeof strokes; size?:number}) {
  return <svg width={size} height={size} aria-hidden="true" viewBox="0 0 24 24" stroke="currentColor" strokeWidth="1.65" strokeLinecap="round" strokeLinejoin="round" fill="none"><path d={strokes[name]}/></svg>;
}
