import useSWR from "swr";
import { CameraPeople } from "@/types/people";

export function useCameraPeople(
  camera: string | undefined,
  enabled: boolean,
  refreshInterval: number,
) {
  return useSWR<CameraPeople>(enabled && camera ? `${camera}/people` : null, {
    refreshInterval,
    dedupingInterval: refreshInterval / 2,
    keepPreviousData: false,
    revalidateOnFocus: false,
  });
}
