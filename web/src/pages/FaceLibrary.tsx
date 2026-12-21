import {
  LuChevronDown,
  LuFolderCheck,
  LuHistory,
  LuImagePlus,
  LuPencil,
  LuRefreshCw,
  LuScanFace,
  LuSearch,
  LuTrash2,
  LuUsersRound,
} from "react-icons/lu";
import ViewHeading from "@/components/ViewHeading";
import { Input } from "@/components/ui/input";
import { baseUrl } from "@/api/baseUrl";
import AddFaceIcon from "@/components/icons/AddFaceIcon";
import ActivityIndicator from "@/components/indicators/activity-indicator";
import { EmptyCard } from "@/components/card/EmptyCard";
import CreateFaceWizardDialog from "@/components/overlay/detail/FaceCreateWizardDialog";
import TextEntryDialog from "@/components/overlay/dialog/TextEntryDialog";
import UploadImageDialog from "@/components/overlay/dialog/UploadImageDialog";
import FaceSelectionDialog from "@/components/overlay/FaceSelectionDialog";
import { Button, buttonVariants } from "@/components/ui/button";
import BlurredIconButton from "@/components/button/BlurredIconButton";
import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
} from "@/components/ui/alert-dialog";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
  DropdownMenuSeparator,
} from "@/components/ui/dropdown-menu";
import { Toaster } from "@/components/ui/sonner";
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from "@/components/ui/tooltip";
import useKeyboardListener from "@/hooks/use-keyboard-listener";
import useOptimisticState from "@/hooks/use-optimistic-state";

import { Event } from "@/types/event";
import { FaceLibraryData } from "@/types/face";
import { FrigateConfig } from "@/types/frigateConfig";
import { TooltipPortal } from "@radix-ui/react-tooltip";
import apiClient from "@/api/client";
import {
  MutableRefObject,
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import { isDesktop, isMobileOnly } from "@/utils/device";
import { Trans, useTranslation } from "react-i18next";
import { toast } from "sonner";
import useSWR from "swr";
import {
  ClassificationCard,
  GroupedClassificationCard,
} from "@/components/card/ClassificationCard";
import {
  ClassificationItemData,
  ClassifiedEvent,
} from "@/types/classification";

const faceGridClass =
  "scrollbar-container grid h-full grid-cols-2 content-start gap-3 overflow-y-auto p-1 sm:grid-cols-[repeat(auto-fill,minmax(156px,1fr))] md:gap-4";

export default function FaceLibrary() {
  const { t } = useTranslation(["views/faceLibrary"]);

  const { data: config } = useSWR<FrigateConfig>("config");

  useEffect(() => {
    document.title = t("documentTitle");
  }, [t]);

  const [page, setPage] = useState<string>("train");
  const [pageToggle, setPageToggle] = useOptimisticState(page, setPage, 100);

  const { data: faceData, mutate: refreshFaces } =
    useSWR<FaceLibraryData>("faces");

  const faces = useMemo<string[]>(
    () =>
      faceData
        ? Object.keys(faceData)
            .filter((face) => face != "train")
            .sort()
        : [],
    [faceData],
  );
  const faceImages = useMemo<string[]>(
    () => (pageToggle && faceData ? (faceData[pageToggle] ?? []) : []),
    [pageToggle, faceData],
  );

  const trainImages = useMemo<string[]>(
    () => faceData?.["train"] || [],
    [faceData],
  );

  const [upload, setUpload] = useState(false);
  const [addFace, setAddFace] = useState(false);

  // input focus for keyboard shortcuts
  const onUploadImage = useCallback(
    (file: File) => {
      const formData = new FormData();
      formData.append("file", file);
      apiClient
        .post(`faces/${pageToggle}/register`, formData)
        .then((resp) => {
          if (resp.status == 200) {
            setUpload(false);
            refreshFaces();
            toast.success(t("toast.success.uploadedImage"), {
              position: "top-center",
            });
          }
        })
        .catch((error) => {
          const errorMessage =
            error.response?.data?.message ||
            error.response?.data?.detail ||
            "Unknown error";
          toast.error(t("toast.error.uploadingImageFailed", { errorMessage }), {
            position: "top-center",
          });
        });
    },
    [pageToggle, refreshFaces, t],
  );

  const [selectedFaces, setSelectedFaces] = useState<string[]>([]);

  const onClickFaces = useCallback(
    (images: string[], ctrl: boolean) => {
      if (selectedFaces.length == 0 && !ctrl) {
        return;
      }

      let newSelectedFaces = [...selectedFaces];

      images.forEach((imageId) => {
        const index = newSelectedFaces.indexOf(imageId);

        if (index != -1) {
          if (selectedFaces.length == 1) {
            newSelectedFaces = [];
          } else {
            const copy = [
              ...newSelectedFaces.slice(0, index),
              ...newSelectedFaces.slice(index + 1),
            ];
            newSelectedFaces = copy;
          }
        } else {
          newSelectedFaces.push(imageId);
        }
      });

      setSelectedFaces(newSelectedFaces);
    },
    [selectedFaces, setSelectedFaces],
  );

  const [deleteDialogOpen, setDeleteDialogOpen] = useState<{
    name: string;
    ids: string[];
  } | null>(null);

  const onDelete = useCallback(
    (name: string, ids: string[], isName: boolean = false) => {
      apiClient
        .post(`/faces/${name}/delete`, { ids })
        .then((resp) => {
          setSelectedFaces([]);

          if (resp.status == 200) {
            if (isName) {
              toast.success(
                t("toast.success.deletedName", { count: ids.length }),
                {
                  position: "top-center",
                },
              );
            } else {
              toast.success(
                t("toast.success.deletedFace", { count: ids.length }),
                {
                  position: "top-center",
                },
              );
            }

            if (faceImages.length == 1) {
              setPageToggle("train");
            }

            refreshFaces();
          }
        })
        .catch((error) => {
          const errorMessage =
            error.response?.data?.message ||
            error.response?.data?.detail ||
            "Unknown error";
          if (isName) {
            toast.error(t("toast.error.deleteNameFailed", { errorMessage }), {
              position: "top-center",
            });
          } else {
            toast.error(t("toast.error.deleteFaceFailed", { errorMessage }), {
              position: "top-center",
            });
          }
        });
    },
    [faceImages, refreshFaces, setPageToggle, t],
  );

  const onRename = useCallback(
    (oldName: string, newName: string) => {
      apiClient
        .put(`/faces/${oldName}/rename`, { new_name: newName })
        .then((resp) => {
          if (resp.status === 200) {
            toast.success(t("toast.success.renamedFace", { name: newName }), {
              position: "top-center",
            });
            setPageToggle("train");
            refreshFaces();
          }
        })
        .catch((error) => {
          const errorMessage =
            error.response?.data?.message ||
            error.response?.data?.detail ||
            "Unknown error";
          toast.error(t("toast.error.renameFaceFailed", { errorMessage }), {
            position: "top-center",
          });
        });
    },
    [setPageToggle, refreshFaces, t],
  );

  const onReclassify = useCallback(
    (image: string, newName: string) => {
      apiClient
        .post(`/faces/${pageToggle}/reclassify`, {
          id: image,
          new_name: newName,
        })
        .then((resp) => {
          if (resp.status == 200) {
            toast.success(t("toast.success.reclassifiedFace"), {
              position: "top-center",
            });
            refreshFaces();
          }
        })
        .catch((error) => {
          const errorMessage =
            error.response?.data?.message ||
            error.response?.data?.detail ||
            "Unknown error";
          toast.error(t("toast.error.reclassifyFailed", { errorMessage }), {
            position: "top-center",
          });
        });
    },
    [pageToggle, refreshFaces, t],
  );

  const onBulkTrain = useCallback(
    (trainName: string) => {
      const faceCount = selectedFaces.length;
      const request =
        pageToggle == "train"
          ? apiClient.post(`/faces/train/${trainName}/classify`, {
              training_files: selectedFaces,
            })
          : apiClient.post(`/faces/${pageToggle}/reclassify`, {
              ids: selectedFaces,
              new_name: trainName,
            });

      request
        .then((resp) => {
          if (resp.status == 200) {
            const message =
              pageToggle == "train"
                ? t("toast.success.trainedFaces", {
                    count: faceCount,
                    name: trainName,
                  })
                : t("toast.success.reclassifiedFaces", {
                    count: faceCount,
                    name: trainName,
                  });
            toast.success(message, {
              position: "top-center",
            });
            setSelectedFaces([]);
            refreshFaces();
          }
        })
        .catch((error) => {
          const errorMessage =
            error.response?.data?.message ||
            error.response?.data?.detail ||
            "Unknown error";
          const message =
            pageToggle == "train"
              ? t("toast.error.trainFailed", { errorMessage })
              : t("toast.error.reclassifyFailed", { errorMessage });
          toast.error(message, {
            position: "top-center",
          });
        });
    },
    [pageToggle, selectedFaces, refreshFaces, t],
  );

  const contentRef = useRef<HTMLDivElement | null>(null);
  useKeyboardListener(
    ["a", "Escape"],
    (key, modifiers) => {
      if (!modifiers.down) {
        return true;
      }

      switch (key) {
        case "a":
          if (modifiers.ctrl && !modifiers.repeat) {
            if (selectedFaces.length) {
              setSelectedFaces([]);
            } else {
              setSelectedFaces([
                ...(pageToggle === "train" ? trainImages : faceImages),
              ]);
            }

            return true;
          }
          break;
        case "Escape":
          setSelectedFaces([]);
          return true;
      }

      return false;
    },
    contentRef,
  );

  useEffect(() => {
    setSelectedFaces([]);
  }, [pageToggle]);

  if (!config) {
    return <ActivityIndicator />;
  }

  return (
    <div className="flex size-full flex-col gap-3 p-3 md:gap-4 md:p-5">
      <Toaster />

      <AlertDialog
        open={!!deleteDialogOpen}
        onOpenChange={() => setDeleteDialogOpen(null)}
      >
        <AlertDialogContent>
          <AlertDialogHeader>
            <AlertDialogTitle>{t("deleteFaceAttempts.title")}</AlertDialogTitle>
          </AlertDialogHeader>
          <AlertDialogDescription>
            <Trans
              ns="views/faceLibrary"
              values={{ count: deleteDialogOpen?.ids.length }}
            >
              deleteFaceAttempts.desc
            </Trans>
          </AlertDialogDescription>
          <AlertDialogFooter>
            <AlertDialogCancel>
              {t("button.cancel", { ns: "common" })}
            </AlertDialogCancel>
            <AlertDialogAction
              className={buttonVariants({ variant: "destructive" })}
              onClick={() => {
                if (deleteDialogOpen) {
                  onDelete(deleteDialogOpen.name, deleteDialogOpen.ids);
                  setDeleteDialogOpen(null);
                }
              }}
            >
              {t("button.delete", { ns: "common" })}
            </AlertDialogAction>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>

      <UploadImageDialog
        open={upload}
        title={t("uploadFaceImage.title")}
        description={t("uploadFaceImage.desc", { pageToggle })}
        setOpen={setUpload}
        onSave={onUploadImage}
      />

      <CreateFaceWizardDialog
        open={addFace}
        setOpen={setAddFace}
        onFinish={refreshFaces}
      />

      <div className="flex shrink-0 flex-wrap items-center justify-between gap-2">
        <ViewHeading
          icon={LuScanFace}
          title={t("menu.faceLibrary", { ns: "common" })}
        />

        {selectedFaces?.length > 0 ? (
          <div className="flex max-w-full flex-wrap items-center gap-2">
            <div className="flex flex-wrap items-center text-sm text-muted-foreground">
              <div className="p-1">
                {t("selected", {
                  ns: "views/events",
                  count: selectedFaces.length,
                })}
              </div>
              <div className="p-1">{"|"}</div>
              <Button
                size="sm"
                variant="ghost"
                onClick={() => setSelectedFaces([])}
              >
                {t("button.unselect", { ns: "common" })}
              </Button>
              {selectedFaces.length <
                (pageToggle === "train"
                  ? trainImages.length
                  : faceImages.length) && (
                <>
                  <div className="p-1">{"|"}</div>
                  <Button
                    size="sm"
                    variant="ghost"
                    onClick={() =>
                      setSelectedFaces([
                        ...(pageToggle === "train" ? trainImages : faceImages),
                      ])
                    }
                  >
                    {t("select_all", { ns: "views/events" })}
                  </Button>
                </>
              )}
            </div>
            <FaceSelectionDialog
              faceNames={faces}
              excludeName={pageToggle != "train" ? pageToggle : undefined}
              dialogLabel={
                pageToggle == "train" ? t("trainFaceAs") : t("reclassifyFaceAs")
              }
              tooltipLabel={
                pageToggle == "train" ? t("trainFace") : t("reclassifyFace")
              }
              onTrainAttempt={onBulkTrain}
            >
              <Button
                variant="select"
                aria-label={
                  pageToggle === "train"
                    ? t("button.trainFaces")
                    : t("button.reclassifyFaces")
                }
                className="flex gap-2"
              >
                <AddFaceIcon className="size-7 rounded-md p-1 text-secondary-foreground" />
                {isDesktop &&
                  (pageToggle == "train"
                    ? t("button.trainFaces")
                    : t("button.reclassifyFaces"))}
              </Button>
            </FaceSelectionDialog>
            <Button
              className="flex gap-2"
              aria-label={t("button.deleteFaceAttempts")}
              onClick={() =>
                setDeleteDialogOpen({ name: pageToggle, ids: selectedFaces })
              }
            >
              <LuTrash2 className="size-7 rounded-md p-1 text-secondary-foreground" />
              {isDesktop && t("button.deleteFaceAttempts")}
            </Button>
          </div>
        ) : (
          <div className="flex max-w-full flex-wrap items-center gap-2">
            <Button
              variant="select"
              aria-label={t("button.addFace")}
              className="flex gap-2"
              onClick={() => setAddFace(true)}
            >
              <LuScanFace className="size-5" />
              {isDesktop && t("button.addFace")}
            </Button>
            {pageToggle != "train" && (
              <Button
                aria-label={t("button.uploadImage")}
                className="flex gap-2"
                onClick={() => setUpload(true)}
              >
                <LuImagePlus className="size-7 rounded-md p-1 text-secondary-foreground" />
                {isDesktop && t("button.uploadImage")}
              </Button>
            )}
          </div>
        )}
      </div>
      <div className="flex min-h-0 flex-1 flex-col gap-3 lg:flex-row lg:gap-5">
        {faces.length > 0 && faceData && (
          <CollectionBrowser
            faces={faces}
            data={faceData}
            current={pageToggle}
            onSelect={setPageToggle}
          />
        )}
        <section className="flex min-h-0 min-w-0 flex-1 flex-col gap-3">
          <div className="flex items-center justify-between border-b border-secondary-highlight pb-2">
            <LibrarySelector
              pageToggle={pageToggle}
              faceData={faceData}
              faces={faces}
              trainImages={trainImages}
              setPageToggle={setPageToggle}
              onDelete={onDelete}
              onRename={onRename}
            />

            {faceImages.length > 0 && !selectedFaces.length && (
              <Button
                size="sm"
                variant="ghost"
                onClick={() => setSelectedFaces([...faceImages])}
              >
                {t("select_all", { ns: "views/events" })}
              </Button>
            )}
          </div>
          <div key={pageToggle} className="relative min-h-0 flex-1">
            {pageToggle === "train" ? (
              <TrainingGrid
                config={config}
                contentRef={contentRef}
                attemptImages={trainImages}
                faceNames={faces}
                selectedFaces={selectedFaces}
                isLoading={faceData === undefined}
                onClickFaces={onClickFaces}
                onAddFace={() => setAddFace(true)}
                onRefresh={refreshFaces}
              />
            ) : (
              <FaceGrid
                contentRef={contentRef}
                faceImages={faceImages}
                faceNames={faces}
                pageToggle={pageToggle}
                selectedFaces={selectedFaces}
                onClickFaces={onClickFaces}
                onDelete={onDelete}
                onReclassify={onReclassify}
              />
            )}
          </div>
        </section>
      </div>
    </div>
  );
}

function CollectionBrowser({
  faces,
  data,
  current,
  onSelect,
}: {
  faces: string[];
  data: FaceLibraryData;
  current: string;
  onSelect: (name: string) => void;
}) {
  const { t } = useTranslation(["views/faceLibrary"]);
  const [query, setQuery] = useState("");
  const matches = faces.filter((name) =>
    name.toLocaleLowerCase().includes(query.trim().toLocaleLowerCase()),
  );
  return (
    <nav
      aria-label={t("collections")}
      className="flex shrink-0 flex-col gap-2 rounded-2xl border border-secondary-highlight bg-background_alt p-2 lg:min-h-0 lg:w-64 lg:p-3"
    >
      <div className="hidden items-center gap-2 px-1 py-2 text-sm font-medium lg:flex">
        <LuUsersRound className="size-4" />
        {t("collections")}
        <span className="ml-auto text-muted-foreground">{faces.length}</span>
      </div>
      {(faces.length > 4 || query) && (
        <div className="relative">
          <LuSearch className="absolute top-3 left-3 size-4 text-muted-foreground" />
          <Input
            type="search"
            className="rounded-xl pl-9"
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            aria-label={t("search")}
            placeholder={t("search")}
          />
        </div>
      )}
      <div className="scrollbar-container flex gap-1 overflow-x-auto lg:flex-col lg:overflow-y-auto">
        {["train", ...matches].map((name) => {
          const recent = name === "train";
          const portrait = data[name]?.[0];
          return (
            <Button
              key={name}
              variant="ghost"
              aria-pressed={name === current}
              onClick={() => onSelect(name)}
              className="h-12 max-w-48 shrink-0 justify-start gap-2 rounded-xl px-2 text-primary aria-pressed:bg-selected/15 lg:max-w-full"
            >
              {recent ? (
                <LuHistory className="size-8 shrink-0 p-1.5 text-selected" />
              ) : portrait ? (
                <img
                  loading="lazy"
                  alt=""
                  className="size-8 shrink-0 rounded-full bg-secondary object-cover"
                  src={`${baseUrl}clips/faces/${encodeURIComponent(name)}/${encodeURIComponent(portrait)}`}
                />
              ) : (
                <LuScanFace className="size-8 shrink-0 p-1" />
              )}
              <span className="truncate smart-capitalize">
                {recent ? t("train.titleShort") : name}
              </span>
              <span className="ml-auto rounded-md bg-background px-1.5 py-0.5 text-xs tabular-nums">
                {data[name]?.length ?? 0}
              </span>
            </Button>
          );
        })}
        {!matches.length && (
          <span
            role="status"
            className="self-center p-2 text-sm text-muted-foreground"
          >
            {t("noMatches")}
          </span>
        )}
      </div>
    </nav>
  );
}

type LibrarySelectorProps = {
  pageToggle: string | undefined;
  faceData?: FaceLibraryData;
  faces: string[];
  trainImages: string[];
  setPageToggle: (toggle: string) => void;
  onDelete: (name: string, ids: string[], isName: boolean) => void;
  onRename: (old_name: string, new_name: string) => void;
};
function LibrarySelector({
  pageToggle,
  faceData,
  faces,
  trainImages,
  setPageToggle,
  onDelete,
  onRename,
}: LibrarySelectorProps) {
  const { t } = useTranslation(["views/faceLibrary"]);
  const [confirmDelete, setConfirmDelete] = useState<string | null>(null);
  const [renameFace, setRenameFace] = useState<string | null>(null);

  const handleDeleteFace = useCallback(
    (faceName: string) => {
      const imageIds = faceData?.[faceName] || [];

      onDelete(faceName, imageIds, true);
      setPageToggle("train");
    },
    [faceData, onDelete, setPageToggle],
  );

  const handleSetOpen = useCallback(
    (open: boolean) => {
      setRenameFace(open ? renameFace : null);
    },
    [renameFace],
  );

  const pageTitle = useMemo(() => {
    if (pageToggle != "train") {
      return pageToggle;
    }

    if (isMobileOnly) {
      return t("train.titleShort");
    }

    return t("train.title");
  }, [pageToggle, t]);

  return (
    <>
      <Dialog
        open={!!confirmDelete}
        onOpenChange={(open) => !open && setConfirmDelete(null)}
      >
        <DialogContent>
          <DialogHeader>
            <DialogTitle>{t("deleteFaceLibrary.title")}</DialogTitle>
            <DialogDescription>
              {t("deleteFaceLibrary.desc", { name: confirmDelete })}
            </DialogDescription>
          </DialogHeader>
          <div className="flex justify-end gap-2">
            <Button variant="outline" onClick={() => setConfirmDelete(null)}>
              {t("button.cancel", { ns: "common" })}
            </Button>
            <Button
              variant="destructive"
              onClick={() => {
                if (confirmDelete) {
                  handleDeleteFace(confirmDelete);
                  setConfirmDelete(null);
                }
              }}
            >
              {t("button.delete", { ns: "common" })}
            </Button>
          </div>
        </DialogContent>
      </Dialog>

      <TextEntryDialog
        open={!!renameFace}
        setOpen={handleSetOpen}
        title={t("renameFace.title")}
        description={t("renameFace.desc", { name: renameFace })}
        onSave={(newName) => {
          onRename(renameFace!, newName);
          setRenameFace(null);
        }}
        defaultValue={renameFace || ""}
        regexPattern={/^[\p{L}\p{N}\s'_-]{1,50}$/u}
        regexErrorMessage={t("description.invalidName")}
        forbiddenPattern={/#/}
        forbiddenErrorMessage={t("description.nameCannotContainHash")}
      />

      <DropdownMenu>
        <DropdownMenuTrigger asChild>
          <Button className="max-w-[65%] gap-2 rounded-xl smart-capitalize">
            <span className="truncate">{pageTitle}</span>
            <span className="ml-2 text-primary-variant">
              ({(pageToggle && faceData?.[pageToggle]?.length) || 0})
            </span>
            <LuChevronDown className="size-4 shrink-0" />
          </Button>
        </DropdownMenuTrigger>
        <DropdownMenuContent
          className="scrollbar-container max-h-[40dvh] min-w-[220px] overflow-y-auto"
          align="start"
        >
          <DropdownMenuItem
            className="flex cursor-pointer items-center justify-start gap-2"
            aria-label={t("train.aria")}
            onClick={() => setPageToggle("train")}
          >
            <div>{t("train.title")}</div>
            <div className="text-secondary-foreground">
              ({trainImages.length})
            </div>
          </DropdownMenuItem>
          {trainImages.length > 0 && faces.length > 0 && (
            <>
              <DropdownMenuSeparator />
              <div className="mb-1 ml-1.5 text-xs text-secondary-foreground">
                {t("collections")}
              </div>
            </>
          )}
          {Object.values(faces).map((face) => (
            <DropdownMenuItem
              key={face}
              className="group flex items-center justify-between p-0"
            >
              <div
                className="grow cursor-pointer px-2 py-1.5"
                onClick={() => setPageToggle(face)}
              >
                {face}
                <span className="ml-2 text-muted-foreground">
                  ({faceData?.[face].length})
                </span>
              </div>
              <div className="flex gap-0.5 px-2">
                <Tooltip>
                  <TooltipTrigger asChild>
                    <Button
                      variant="ghost"
                      size="icon"
                      className="size-7 lg:opacity-0 lg:transition-opacity lg:group-hover:opacity-100"
                      onClick={(e) => {
                        e.stopPropagation();
                        setRenameFace(face);
                      }}
                    >
                      <LuPencil className="size-4 text-primary" />
                    </Button>
                  </TooltipTrigger>
                  <TooltipPortal>
                    <TooltipContent>{t("button.renameFace")}</TooltipContent>
                  </TooltipPortal>
                </Tooltip>
                <Tooltip>
                  <TooltipTrigger asChild>
                    <Button
                      variant="ghost"
                      size="icon"
                      className="size-7 lg:opacity-0 lg:transition-opacity lg:group-hover:opacity-100"
                      onClick={(e) => {
                        e.stopPropagation();
                        setConfirmDelete(face);
                      }}
                    >
                      <LuTrash2 className="size-4 text-destructive" />
                    </Button>
                  </TooltipTrigger>
                  <TooltipPortal>
                    <TooltipContent>{t("button.deleteFace")}</TooltipContent>
                  </TooltipPortal>
                </Tooltip>
              </div>
            </DropdownMenuItem>
          ))}
        </DropdownMenuContent>
      </DropdownMenu>
    </>
  );
}

type TrainingGridProps = {
  config: FrigateConfig;
  contentRef: MutableRefObject<HTMLDivElement | null>;
  attemptImages: string[];
  faceNames: string[];
  selectedFaces: string[];
  isLoading: boolean;
  onClickFaces: (images: string[], ctrl: boolean) => void;
  onAddFace: () => void;
  onRefresh: (
    data?:
      | FaceLibraryData
      | Promise<FaceLibraryData>
      | ((
          currentData: FaceLibraryData | undefined,
        ) => FaceLibraryData | undefined),
    opts?: boolean | { revalidate?: boolean },
  ) => Promise<FaceLibraryData | undefined>;
};
function TrainingGrid({
  config,
  contentRef,
  attemptImages,
  faceNames,
  selectedFaces,
  isLoading,
  onClickFaces,
  onAddFace,
  onRefresh,
}: TrainingGridProps) {
  const { t } = useTranslation(["views/faceLibrary"]);

  const faceGroups = useMemo(() => {
    const groups: { [eventId: string]: ClassificationItemData[] } = {};

    const faces = attemptImages
      .map((image) => {
        const parts = image.split("-");

        try {
          return {
            filename: image,
            filepath: `clips/faces/train/${image}`,
            timestamp: Number.parseFloat(parts[2]),
            eventId: `${parts[0]}-${parts[1]}`,
            name: parts[3],
            score: Number.parseFloat(parts[4]),
          };
        } catch {
          return null;
        }
      })
      .filter((v) => v != null);

    faces
      .sort((a, b) => a.eventId.localeCompare(b.eventId))
      .reverse()
      .forEach((face) => {
        if (groups[face.eventId]) {
          groups[face.eventId].push(face);
        } else {
          groups[face.eventId] = [face];
        }
      });

    return groups;
  }, [attemptImages]);

  const eventIdsQuery = useMemo(
    () => Object.keys(faceGroups).join(","),
    [faceGroups],
  );

  const { data: events } = useSWR<Event[]>(
    eventIdsQuery ? ["event_ids", { ids: eventIdsQuery }] : null,
  );

  if (attemptImages.length == 0) {
    if (isLoading) {
      return (
        <ActivityIndicator className="absolute top-1/2 left-1/2 -translate-x-1/2 -translate-y-1/2 items-center text-center" />
      );
    }

    if (faceNames.length == 0) {
      return (
        <EmptyCard
          className="absolute top-1/2 left-1/2 -translate-x-1/2 -translate-y-1/2 items-center text-center"
          icon={<AddFaceIcon className="size-16" />}
          title={t("train.emptyNoLibrary.title")}
          description={t("train.emptyNoLibrary.description")}
          buttonText={t("button.addFace")}
          onClick={onAddFace}
        />
      );
    }

    return (
      <div className="flex h-full flex-col items-center justify-center gap-3 rounded-2xl border border-dashed border-secondary-highlight p-4 text-center text-sm text-muted-foreground">
        <LuFolderCheck className="size-12 rounded-2xl bg-selected/10 p-2.5 text-selected" />
        {t("train.empty")}
      </div>
    );
  }

  return (
    <div ref={contentRef} className={faceGridClass}>
      {Object.entries(faceGroups).map(([key, group]) => {
        const event = events?.find((ev) => ev.id == key);
        return (
          <div key={key} className="aspect-square w-full">
            <FaceAttemptGroup
              config={config}
              group={group}
              event={event}
              faceNames={faceNames}
              selectedFaces={selectedFaces}
              onClickFaces={onClickFaces}
              onRefresh={onRefresh}
            />
          </div>
        );
      })}
    </div>
  );
}

type FaceAttemptGroupProps = {
  config: FrigateConfig;
  group: ClassificationItemData[];
  event?: Event;
  faceNames: string[];
  selectedFaces: string[];
  onClickFaces: (image: string[], ctrl: boolean) => void;
  onRefresh: (
    data?:
      | FaceLibraryData
      | Promise<FaceLibraryData>
      | ((
          currentData: FaceLibraryData | undefined,
        ) => FaceLibraryData | undefined),
    opts?: boolean | { revalidate?: boolean },
  ) => Promise<FaceLibraryData | undefined>;
};
function FaceAttemptGroup({
  config,
  group,
  event,
  faceNames,
  selectedFaces,
  onClickFaces,
  onRefresh,
}: FaceAttemptGroupProps) {
  const { t } = useTranslation(["views/faceLibrary", "views/explore"]);

  const threshold = useMemo(() => {
    return {
      recognition: config.face_recognition.recognition_threshold,
      unknown: config.face_recognition.unknown_score,
    };
  }, [config]);

  const handleClickEvent = useCallback(
    (meta: boolean) => {
      if (!meta) {
        return;
      } else {
        const anySelected =
          group.find((face) => selectedFaces.includes(face.filename)) !=
          undefined;

        if (anySelected) {
          const toDeselect: string[] = [];
          group.forEach((face) => {
            if (selectedFaces.includes(face.filename)) {
              toDeselect.push(face.filename);
            }
          });
          onClickFaces(toDeselect, false);
        } else {
          onClickFaces(
            group.map((face) => face.filename),
            true,
          );
        }
      }
    },
    [group, selectedFaces, onClickFaces],
  );

  const onTrainAttempt = useCallback(
    (data: ClassificationItemData, trainName: string) => {
      apiClient
        .post(`/faces/train/${trainName}/classify`, {
          training_file: data.filename,
        })
        .then((resp) => {
          if (resp.status == 200) {
            toast.success(t("toast.success.trainedFace"), {
              position: "top-center",
              closeButton: true,
            });
            onRefresh();
          }
        })
        .catch((error) => {
          const errorMessage =
            error.response?.data?.message ||
            error.response?.data?.detail ||
            "Unknown error";
          toast.error(t("toast.error.trainFailed", { errorMessage }), {
            position: "top-center",
          });
        });
    },
    [onRefresh, t],
  );

  const onReprocess = useCallback(
    (data: ClassificationItemData) => {
      apiClient
        .post<{
          success: boolean;
          face_name: string;
          score: number;
          message?: string;
        }>(`/faces/reprocess`, { training_file: data.filename })
        .then((resp) => {
          if (resp.status == 200 && resp.data?.success) {
            const { face_name, score } = resp.data;
            const oldFilename = data.filename;
            const parts = oldFilename.split("-");
            const newFilename = `${parts[0]}-${parts[1]}-${parts[2]}-${face_name}-${score}.webp`;

            onRefresh(
              (currentData: FaceLibraryData | undefined) => {
                if (!currentData?.train) return currentData;

                return {
                  ...currentData,
                  train: currentData.train.map((filename: string) =>
                    filename === oldFilename ? newFilename : filename,
                  ),
                };
              },
              { revalidate: true },
            );

            toast.success(
              t("toast.success.updatedFaceScore", {
                name: face_name,
                score: score.toFixed(2),
              }),
              {
                position: "top-center",
              },
            );
          } else if (resp.data?.success === false) {
            const errorMessage = resp.data?.message || "Unknown error";
            toast.error(
              t("toast.error.updateFaceScoreFailed", { errorMessage }),
              {
                position: "top-center",
              },
            );
          }
        })
        .catch((error) => {
          const errorMessage =
            error.response?.data?.message ||
            error.response?.data?.detail ||
            "Unknown error";
          toast.error(
            t("toast.error.updateFaceScoreFailed", { errorMessage }),
            {
              position: "top-center",
            },
          );
        });
    },
    [onRefresh, t],
  );

  const classifiedEvent: ClassifiedEvent | undefined = useMemo(() => {
    if (!event) {
      return undefined;
    }

    return {
      id: event.id,
      label: event.sub_label,
      score: event.data?.sub_label_score,
    };
  }, [event]);

  return (
    <GroupedClassificationCard
      group={group}
      classifiedEvent={classifiedEvent}
      threshold={threshold}
      selectedItems={selectedFaces}
      i18nLibrary="views/faceLibrary"
      objectType="person"
      noClassificationLabel="details.unknown"
      onClick={(data) => {
        if (data) {
          onClickFaces([data.filename], true);
        } else {
          handleClickEvent(true);
        }
      }}
    >
      {(data) => (
        <>
          <FaceSelectionDialog
            faceNames={faceNames}
            onTrainAttempt={(name) => onTrainAttempt(data, name)}
          >
            <BlurredIconButton>
              <AddFaceIcon className="size-5" />
            </BlurredIconButton>
          </FaceSelectionDialog>
          <Tooltip>
            <TooltipTrigger asChild>
              <BlurredIconButton onClick={() => onReprocess(data)}>
                <LuRefreshCw className="size-5" />
              </BlurredIconButton>
            </TooltipTrigger>
            <TooltipContent>{t("button.reprocessFace")}</TooltipContent>
          </Tooltip>
        </>
      )}
    </GroupedClassificationCard>
  );
}

type FaceGridProps = {
  contentRef: MutableRefObject<HTMLDivElement | null>;
  faceImages: string[];
  faceNames: string[];
  pageToggle: string;
  selectedFaces: string[];
  onClickFaces: (images: string[], ctrl: boolean) => void;
  onDelete: (name: string, ids: string[]) => void;
  onReclassify: (image: string, newName: string) => void;
};
function FaceGrid({
  contentRef,
  faceImages,
  faceNames,
  pageToggle,
  selectedFaces,
  onClickFaces,
  onDelete,
  onReclassify,
}: FaceGridProps) {
  const { t } = useTranslation(["views/faceLibrary"]);

  const sortedFaces = useMemo(
    () => [...faceImages].sort().reverse(),
    [faceImages],
  );

  if (sortedFaces.length === 0) {
    return (
      <div className="flex h-full flex-col items-center justify-center gap-3 rounded-2xl border border-dashed border-secondary-highlight p-4 text-center text-sm text-muted-foreground">
        <LuFolderCheck className="size-12 rounded-2xl bg-selected/10 p-2.5 text-selected" />
        {t("nofaces")}
      </div>
    );
  }

  return (
    <div ref={contentRef} className={faceGridClass}>
      {sortedFaces.map((image: string) => (
        <div key={image} className="aspect-square w-full">
          <ClassificationCard
            data={{
              name: pageToggle,
              filename: image,
              filepath: `clips/faces/${pageToggle}/${image}`,
            }}
            selected={selectedFaces.includes(image)}
            clickable={selectedFaces.length > 0}
            i18nLibrary="views/faceLibrary"
            onClick={(data, meta) => onClickFaces([data.filename], meta)}
          >
            <FaceSelectionDialog
              faceNames={faceNames}
              excludeName={pageToggle}
              dialogLabel={t("reclassifyFaceAs")}
              tooltipLabel={t("reclassifyFace")}
              onTrainAttempt={(newName) => onReclassify(image, newName)}
            >
              <BlurredIconButton>
                <AddFaceIcon className="size-5" />
              </BlurredIconButton>
            </FaceSelectionDialog>
            <Tooltip>
              <TooltipTrigger>
                <LuTrash2
                  className="size-5 cursor-pointer text-gray-200 hover:text-danger"
                  onClick={(e) => {
                    e.stopPropagation();
                    onDelete(pageToggle, [image]);
                  }}
                />
              </TooltipTrigger>
              <TooltipContent>{t("button.deleteFaceAttempts")}</TooltipContent>
            </Tooltip>
          </ClassificationCard>
        </div>
      ))}
    </div>
  );
}
