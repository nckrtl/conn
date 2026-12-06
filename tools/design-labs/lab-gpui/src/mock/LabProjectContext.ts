import { createContext, useContext } from "react";
import { useLabChoice } from "./labState";

export const LabProjectContext = createContext("No project");

/** Whether the open thread has a project. Defaults to the fixture thread's own; the inspector can flip it. */
export function useHasProject() {
  const project = useContext(LabProjectContext);
  const own = project === "No project" ? "none" : "linked";
  return useLabChoice("Thread", "project", "Project", ["linked", "none"], own) === "linked";
}
