export type PathPoint = [[number, number], number];

export type PersonCandidate = {
  name: string;
  likelihood: number;
};

export type TrackedPerson = {
  id: string;
  name: string | null;
  confidence: number | null;
  // face: recognized, memory: carried over from an earlier track,
  // label: set by hand or by another model
  source: "face" | "memory" | "label" | null;
  candidates: PersonCandidate[];
  box: [number, number, number, number];
  stationary: boolean;
  start_time: number;
  last_face_time: number | null;
  zones: string[];
  path: PathPoint[];
};

export type RememberedPerson = {
  id: string;
  name: string;
  confidence: number;
  box: [number, number, number, number];
  last_seen: number;
  last_face_time: number | null;
  path: PathPoint[];
};

export type CameraPeople = {
  frame_time: number;
  people: TrackedPerson[];
  remembered: RememberedPerson[];
};
