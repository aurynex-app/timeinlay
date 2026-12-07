/** 記録の各値を項目名と対にして表示する。 */

/** 確定した値を文字として挿入し、項目名と対にして読み取れるようにする。 */
export function describeValues(className: string, fields: readonly [string, string][]): HTMLDListElement {
  const list = document.createElement("dl");
  list.className = className;
  for (const [label, value] of fields) {
    const field = document.createElement("div");
    const term = document.createElement("dt");
    term.textContent = label;
    const description = document.createElement("dd");
    description.textContent = value;
    field.append(term, description);
    list.append(field);
  }
  return list;
}
