//! gRPC `ActionFileService`: lets Taurus and actions upload and download files and manage
//! the project's file tree (folders, move, delete) without file content ever
//! passing through gRPC. Aquila only hands out short-lived signed URLs
//! obtained from the Sagittarius gateway; the caller then transfers the bytes
//! over HTTP itself (PUT to upload, GET to download).
//!
//! Each RPC verifies a provisioned action JWT or the Taurus runtime JWT.
//! Other runtime identities have no access. Taurus uses the same service as
//! actions and supplies its project and top-level execution from the engine.
//!
//! Context (`project_id` / `execution_identifier`) is passed through to
//! Sagittarius, which authorizes it: Aquila has no general registry of live
//! executions (only action-triggered ones are tracked, keyed by execution id
//! and without project or owning action), so it cannot validate it itself.
//! Likewise path syntax is left to Sagittarius; Aquila only rejects requests
//! that are cheap to recognise as malformed.
//!
//! Every RPC follows the same pipeline, implemented once in
//! [`AquilaActionFileService::call`]: authenticate, require a Sagittarius
//! connection, validate, forward to the gateway, map the answer.

use std::{
    future::Future,
    time::{SystemTime, UNIX_EPOCH},
};

use tonic::{Request, Response, Status};
use tucana::{
    aquila::{
        FileDeleteRequest, FileDeleteResponse, FileDownloadUrl, FileDownloadUrlRequest,
        FileDownloadUrlResponse, FileMoveRequest, FileMoveResponse, FileStat, FileStatRequest,
        FileStatResponse, FileUploadUrl, FileUploadUrlRequest, FileUploadUrlResponse,
        FolderCreateRequest, FolderCreateResponse, FolderDeleteRequest, FolderDeleteResponse,
        FolderDeleteResult, FolderListRequest, FolderListResponse, FolderMoveRequest,
        FolderMoveResponse, action_file_service_server::ActionFileService, file_delete_request,
        file_delete_response, file_download_url_response, file_move_request, file_move_response,
        file_stat, file_stat_request, file_stat_response, file_upload_url_response,
        folder_create_response, folder_delete_response, folder_list_response, folder_move_response,
    },
    sagittarius_gateway as gateway,
    shared::{Error as SharedError, ServiceError},
};

use crate::{
    authorization::authorization::extract_token, configuration::service::ServiceConfiguration,
    sagittarius::file_service_client_impl::SagittariusFileServiceClient, telemetry::errors,
    version::runtime_version,
};

const CODE_UNAVAILABLE: &str = "AQ-FILE-0001";
const CODE_INVALID_ARGUMENT: &str = "AQ-FILE-0002";
/// Sagittarius understood the request and rejected it; the category carries
/// Sagittarius' own error code (e.g. `storage_name_taken`).
const CODE_REJECTED: &str = "AQ-FILE-0003";
const CODE_UPSTREAM: &str = "AQ-FILE-0004";

const MAX_LIST_LIMIT: i32 = 1000;

#[derive(Clone)]
pub struct AquilaActionFileService {
    services: ServiceConfiguration,
    /// Client for the Sagittarius gateway; absent in static mode.
    files: Option<SagittariusFileServiceClient>,
}

impl AquilaActionFileService {
    pub fn new(
        services: ServiceConfiguration,
        files: Option<SagittariusFileServiceClient>,
    ) -> Self {
        Self { services, files }
    }

    /// Verifies the caller's JWT and returns its provisioned identity.
    fn authenticate<T>(&self, request: &Request<T>) -> Result<&str, Status> {
        let token = extract_token(request)?;
        self.services
            .authenticate_file_caller(token)
            .ok_or_else(|| {
                log::warn!("Rejected file request reason=invalid_file_caller");
                Status::unauthenticated("invalid file service credentials")
            })
    }

    /// The shared pipeline of every file RPC.
    ///
    /// * `op` names the gateway call in telemetry,
    /// * `validate` rejects malformed requests before they reach Sagittarius,
    /// * `forward` performs the gateway call (it converts the request),
    /// * `finish` turns a successful gateway answer into the response, or an
    ///   `AQ-FILE-0004` message if the answer is unusable.
    ///
    /// A gateway transport error becomes `AQ-FILE-0004`, a `ServiceError`
    /// in the answer becomes `AQ-FILE-0003`.
    async fn call<Req, Gw, Res, Fut>(
        &self,
        request: Request<Req>,
        op: &'static str,
        validate: fn(&Req) -> Result<(), &'static str>,
        forward: impl FnOnce(SagittariusFileServiceClient, Req) -> Fut,
        finish: impl FnOnce(Gw) -> Result<Res, &'static str>,
    ) -> Result<Response<Res>, Status>
    where
        Res: FileReply,
        Gw: GatewayReply,
        Fut: Future<Output = Result<Gw, Status>>,
    {
        let caller = self.authenticate(&request)?;
        let Some(files) = &self.files else {
            return Ok(Response::new(Res::failure(unavailable())));
        };

        let request = request.into_inner();
        if let Err(message) = validate(&request) {
            return Ok(Response::new(Res::failure(invalid_argument(message))));
        }
        log::debug!("File request caller={caller} op={op}");

        let mut response = match forward(files.clone(), request).await {
            Ok(response) => response,
            Err(status) => {
                errors::record_message("dependency", op, status.message(), "");
                return Ok(Response::new(Res::failure(transport_failure(&status))));
            }
        };

        if let Some(error) = response.take_error() {
            return Ok(Response::new(Res::failure(rejected(error))));
        }
        Ok(Response::new(
            finish(response).unwrap_or_else(|message| Res::failure(upstream(message))),
        ))
    }
}

/// An `ActionFileService` response that can carry a failure.
trait FileReply: Sized {
    fn failure(error: SharedError) -> Self;
}

/// A gateway `FileService` response that can carry a Sagittarius error.
trait GatewayReply {
    fn take_error(&mut self) -> Option<ServiceError>;
}

macro_rules! file_reply {
    ($($response:ty => $module:ident),* $(,)?) => {$(
        impl FileReply for $response {
            fn failure(error: SharedError) -> Self {
                Self { data: Some($module::Data::Failure(error)) }
            }
        }
    )*};
}

file_reply!(
    FileUploadUrlResponse => file_upload_url_response,
    FileDownloadUrlResponse => file_download_url_response,
    FileStatResponse => file_stat_response,
    FolderListResponse => folder_list_response,
    FolderCreateResponse => folder_create_response,
    FileMoveResponse => file_move_response,
    FileDeleteResponse => file_delete_response,
    FolderMoveResponse => folder_move_response,
    FolderDeleteResponse => folder_delete_response,
);

macro_rules! gateway_reply {
    ($($response:ty),* $(,)?) => {$(
        impl GatewayReply for $response {
            fn take_error(&mut self) -> Option<ServiceError> {
                self.error.take()
            }
        }
    )*};
}

gateway_reply!(
    gateway::GetFileUploadUrlResponse,
    gateway::GetFileDownloadUrlResponse,
    gateway::FileStatResponse,
    gateway::FolderListResponse,
    gateway::FolderCreateResponse,
    gateway::FileMoveResponse,
    gateway::FileDeleteResponse,
    gateway::FolderMoveResponse,
    gateway::FolderDeleteResponse,
);

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

fn failure(code: &str, category: &str, message: impl Into<String>) -> SharedError {
    SharedError {
        code: code.to_string(),
        category: category.to_string(),
        message: message.into(),
        timestamp: now_millis(),
        version: runtime_version().to_string(),
        ..Default::default()
    }
}

fn unavailable() -> SharedError {
    failure(
        CODE_UNAVAILABLE,
        "Unavailable",
        "file storage requires a Sagittarius connection",
    )
}

fn invalid_argument(message: &str) -> SharedError {
    failure(CODE_INVALID_ARGUMENT, "InvalidArgument", message)
}

fn transport_failure(status: &Status) -> SharedError {
    failure(
        CODE_UPSTREAM,
        "Upstream",
        format!("could not reach Sagittarius: {}", status.message()),
    )
}

/// Sagittarius' rejection: its error code becomes the category.
fn rejected(error: ServiceError) -> SharedError {
    let category = if error.code.is_empty() {
        "Rejected"
    } else {
        &error.code
    };
    failure(CODE_REJECTED, category, error.message)
}

fn upstream(message: &str) -> SharedError {
    failure(CODE_UPSTREAM, "Upstream", message)
}

fn require_project(project_id: i64) -> Result<(), &'static str> {
    if project_id <= 0 {
        return Err("project_id must be greater than zero");
    }
    Ok(())
}

fn require_path(path: &str, field: &'static str) -> Result<(), &'static str> {
    if path.trim().is_empty() {
        return Err(field);
    }
    Ok(())
}

fn require_file_id(id: i64) -> Result<(), &'static str> {
    if id <= 0 {
        return Err("file_id must be greater than zero");
    }
    Ok(())
}

fn validate_upload(request: &FileUploadUrlRequest) -> Result<(), &'static str> {
    if request.file_name.trim().is_empty() {
        return Err("file_name must not be empty");
    }
    if request.content_type.trim().is_empty() {
        return Err("content_type must not be empty");
    }
    require_project(request.project_id)
}

fn validate_download(request: &FileDownloadUrlRequest) -> Result<(), &'static str> {
    if request.id <= 0 {
        return Err("id must be greater than zero");
    }
    require_project(request.project_id)
}

fn validate_stat(request: &FileStatRequest) -> Result<(), &'static str> {
    require_project(request.project_id)?;
    match &request.target {
        None => Err("target must be set"),
        Some(file_stat_request::Target::FileId(id)) => require_file_id(*id),
        Some(file_stat_request::Target::Path(path)) => require_path(path, "path must not be empty"),
    }
}

fn validate_list(request: &FolderListRequest) -> Result<(), &'static str> {
    require_project(request.project_id)?;
    // An empty path lists the project root.
    if !(0..=MAX_LIST_LIMIT).contains(&request.limit) {
        return Err("limit must be between 0 and 1000");
    }
    Ok(())
}

fn validate_create_folder(request: &FolderCreateRequest) -> Result<(), &'static str> {
    require_project(request.project_id)?;
    require_path(&request.path, "path must not be empty")
}

fn validate_move_file(request: &FileMoveRequest) -> Result<(), &'static str> {
    require_project(request.project_id)?;
    match &request.source {
        None => return Err("source must be set"),
        Some(file_move_request::Source::FileId(id)) => require_file_id(*id)?,
        Some(file_move_request::Source::Path(path)) => {
            require_path(path, "path must not be empty")?
        }
    }
    require_path(
        &request.destination_path,
        "destination_path must not be empty",
    )
}

fn validate_delete_file(request: &FileDeleteRequest) -> Result<(), &'static str> {
    require_project(request.project_id)?;
    match &request.target {
        None => Err("target must be set"),
        Some(file_delete_request::Target::FileId(id)) => require_file_id(*id),
        Some(file_delete_request::Target::Path(path)) => {
            require_path(path, "path must not be empty")
        }
    }
}

fn validate_move_folder(request: &FolderMoveRequest) -> Result<(), &'static str> {
    require_project(request.project_id)?;
    require_path(&request.path, "path must not be empty")?;
    require_path(
        &request.destination_path,
        "destination_path must not be empty",
    )
}

fn validate_delete_folder(request: &FolderDeleteRequest) -> Result<(), &'static str> {
    require_project(request.project_id)?;
    require_path(&request.path, "path must not be empty")
}

#[tonic::async_trait]
impl ActionFileService for AquilaActionFileService {
    async fn request_upload(
        &self,
        request: Request<FileUploadUrlRequest>,
    ) -> Result<Response<FileUploadUrlResponse>, Status> {
        self.call(
            request,
            "sagittarius.file.upload_url",
            validate_upload,
            |files, request| async move {
                files
                    .get_file_upload_url(gateway::GetFileUploadUrlRequest {
                        file_name: request.file_name,
                        content_type: request.content_type,
                        expires_at: request.expires_at,
                        project_id: request.project_id,
                        execution_identifier: request.execution_identifier,
                        folder_path: request.folder_path,
                        on_conflict: request.on_conflict,
                    })
                    .await
            },
            |response| {
                if response.url.is_empty() {
                    return Err("Sagittarius returned no upload url");
                }
                Ok(FileUploadUrlResponse {
                    data: Some(file_upload_url_response::Data::Upload(FileUploadUrl {
                        id: response.id,
                        url: response.url,
                        url_expires_at: response.url_expires_at,
                    })),
                })
            },
        )
        .await
    }

    async fn request_download(
        &self,
        request: Request<FileDownloadUrlRequest>,
    ) -> Result<Response<FileDownloadUrlResponse>, Status> {
        self.call(
            request,
            "sagittarius.file.download_url",
            validate_download,
            |files, request| async move {
                files
                    .get_file_download_url(gateway::GetFileDownloadUrlRequest {
                        id: request.id,
                        project_id: request.project_id,
                        execution_identifier: request.execution_identifier,
                    })
                    .await
            },
            |response| {
                if response.url.is_empty() {
                    return Err("Sagittarius returned no download url");
                }
                // Actions rely on the metadata (name, type, size) to handle the content.
                let Some(file) = response.file else {
                    return Err("Sagittarius returned no file metadata");
                };
                Ok(FileDownloadUrlResponse {
                    data: Some(file_download_url_response::Data::Download(
                        FileDownloadUrl {
                            url: response.url,
                            url_expires_at: response.url_expires_at,
                            file: Some(file),
                        },
                    )),
                })
            },
        )
        .await
    }

    async fn stat(
        &self,
        request: Request<FileStatRequest>,
    ) -> Result<Response<FileStatResponse>, Status> {
        self.call(
            request,
            "sagittarius.file.stat",
            validate_stat,
            |files, request| async move {
                files
                    .stat(gateway::FileStatRequest {
                        project_id: request.project_id,
                        execution_identifier: request.execution_identifier,
                        target: request.target.map(|target| match target {
                            file_stat_request::Target::FileId(id) => {
                                gateway::file_stat_request::Target::FileId(id)
                            }
                            file_stat_request::Target::Path(path) => {
                                gateway::file_stat_request::Target::Path(path)
                            }
                        }),
                    })
                    .await
            },
            |response| {
                // No entry means nothing exists at the target; that is not an error.
                let entry = response.entry.map(|entry| match entry {
                    gateway::file_stat_response::Entry::File(file) => file_stat::Entry::File(file),
                    gateway::file_stat_response::Entry::Folder(folder) => {
                        file_stat::Entry::Folder(folder)
                    }
                });
                Ok(FileStatResponse {
                    data: Some(file_stat_response::Data::Stat(FileStat { entry })),
                })
            },
        )
        .await
    }

    async fn list_folder(
        &self,
        request: Request<FolderListRequest>,
    ) -> Result<Response<FolderListResponse>, Status> {
        self.call(
            request,
            "sagittarius.file.list_folder",
            validate_list,
            |files, request| async move {
                files
                    .list_folder(gateway::FolderListRequest {
                        project_id: request.project_id,
                        execution_identifier: request.execution_identifier,
                        path: request.path,
                        recursive: request.recursive,
                        pattern: request.pattern,
                        limit: request.limit,
                        cursor: request.cursor,
                    })
                    .await
            },
            |response| {
                let listing = response
                    .listing
                    .ok_or("Sagittarius returned no folder listing")?;
                Ok(FolderListResponse {
                    data: Some(folder_list_response::Data::Listing(listing)),
                })
            },
        )
        .await
    }

    async fn create_folder(
        &self,
        request: Request<FolderCreateRequest>,
    ) -> Result<Response<FolderCreateResponse>, Status> {
        self.call(
            request,
            "sagittarius.file.create_folder",
            validate_create_folder,
            |files, request| async move {
                files
                    .create_folder(gateway::FolderCreateRequest {
                        project_id: request.project_id,
                        execution_identifier: request.execution_identifier,
                        path: request.path,
                    })
                    .await
            },
            |response| {
                let folder = response
                    .folder
                    .ok_or("Sagittarius returned no folder metadata")?;
                Ok(FolderCreateResponse {
                    data: Some(folder_create_response::Data::Folder(folder)),
                })
            },
        )
        .await
    }

    async fn move_file(
        &self,
        request: Request<FileMoveRequest>,
    ) -> Result<Response<FileMoveResponse>, Status> {
        self.call(
            request,
            "sagittarius.file.move_file",
            validate_move_file,
            |files, request| async move {
                files
                    .move_file(gateway::FileMoveRequest {
                        project_id: request.project_id,
                        execution_identifier: request.execution_identifier,
                        source: request.source.map(|source| match source {
                            file_move_request::Source::FileId(id) => {
                                gateway::file_move_request::Source::FileId(id)
                            }
                            file_move_request::Source::Path(path) => {
                                gateway::file_move_request::Source::Path(path)
                            }
                        }),
                        destination_path: request.destination_path,
                        on_conflict: request.on_conflict,
                    })
                    .await
            },
            |response| {
                let file = response
                    .file
                    .ok_or("Sagittarius returned no file metadata")?;
                Ok(FileMoveResponse {
                    data: Some(file_move_response::Data::File(file)),
                })
            },
        )
        .await
    }

    async fn delete_file(
        &self,
        request: Request<FileDeleteRequest>,
    ) -> Result<Response<FileDeleteResponse>, Status> {
        self.call(
            request,
            "sagittarius.file.delete_file",
            validate_delete_file,
            |files, request| async move {
                files
                    .delete_file(gateway::FileDeleteRequest {
                        project_id: request.project_id,
                        execution_identifier: request.execution_identifier,
                        target: request.target.map(|target| match target {
                            file_delete_request::Target::FileId(id) => {
                                gateway::file_delete_request::Target::FileId(id)
                            }
                            file_delete_request::Target::Path(path) => {
                                gateway::file_delete_request::Target::Path(path)
                            }
                        }),
                    })
                    .await
            },
            |response| {
                let file = response
                    .file
                    .ok_or("Sagittarius returned no file metadata")?;
                Ok(FileDeleteResponse {
                    data: Some(file_delete_response::Data::File(file)),
                })
            },
        )
        .await
    }

    async fn move_folder(
        &self,
        request: Request<FolderMoveRequest>,
    ) -> Result<Response<FolderMoveResponse>, Status> {
        self.call(
            request,
            "sagittarius.file.move_folder",
            validate_move_folder,
            |files, request| async move {
                files
                    .move_folder(gateway::FolderMoveRequest {
                        project_id: request.project_id,
                        execution_identifier: request.execution_identifier,
                        path: request.path,
                        destination_path: request.destination_path,
                    })
                    .await
            },
            |response| {
                let folder = response
                    .folder
                    .ok_or("Sagittarius returned no folder metadata")?;
                Ok(FolderMoveResponse {
                    data: Some(folder_move_response::Data::Folder(folder)),
                })
            },
        )
        .await
    }

    async fn delete_folder(
        &self,
        request: Request<FolderDeleteRequest>,
    ) -> Result<Response<FolderDeleteResponse>, Status> {
        self.call(
            request,
            "sagittarius.file.delete_folder",
            validate_delete_folder,
            |files, request| async move {
                files
                    .delete_folder(gateway::FolderDeleteRequest {
                        project_id: request.project_id,
                        execution_identifier: request.execution_identifier,
                        path: request.path,
                        recursive: request.recursive,
                    })
                    .await
            },
            |response| {
                Ok(FolderDeleteResponse {
                    data: Some(folder_delete_response::Data::Result(FolderDeleteResult {
                        deleted_files: response.deleted_files,
                        deleted_folders: response.deleted_folders,
                    })),
                })
            },
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
    use serde::Serialize;
    use std::time::Duration;
    use tokio::net::TcpListener;
    use tokio_stream::wrappers::TcpListenerStream;
    use tonic::transport::{Channel, Server};
    use tucana::{
        aquila::{
            action_file_service_client::ActionFileServiceClient,
            action_file_service_server::ActionFileServiceServer,
        },
        sagittarius_gateway::{
            GetFileDownloadUrlRequest, GetFileDownloadUrlResponse, GetFileUploadUrlRequest,
            GetFileUploadUrlResponse,
            file_service_server::{FileService, FileServiceServer},
        },
        shared::{FileMetadata, FolderListing, FolderMetadata, ServiceError, file_conflict},
    };

    const BACKEND_TOKEN: &str = "backend-token";

    fn service_error_with_code(message: &str, code: &str) -> Option<ServiceError> {
        Some(ServiceError {
            message: message.into(),
            details: vec![],
            code: code.into(),
        })
    }

    fn file_metadata(id: i64, path: &str) -> FileMetadata {
        FileMetadata {
            id,
            file_name: path.rsplit('/').next().unwrap().into(),
            content_type: "text/plain".into(),
            byte_size: 3,
            checksum: "abc".into(),
            expires_at: None,
            path: path.into(),
        }
    }

    fn folder_metadata(path: &str) -> FolderMetadata {
        FolderMetadata {
            id: 9,
            name: path.rsplit('/').next().unwrap().into(),
            path: path.into(),
        }
    }

    /// Paths the mock gateway reacts to: the Sagittarius rejection and a
    /// transport failure. Everything else succeeds.
    const REJECT: &str = "/reject";
    const BOOM: &str = "/boom";

    fn reject_error() -> Option<ServiceError> {
        service_error_with_code("name already taken", "storage_name_taken")
    }

    /// Applies the REJECT / BOOM convention to a gateway call.
    fn special(path: &str) -> Result<Option<ServiceError>, Status> {
        match path {
            REJECT => Ok(reject_error()),
            BOOM => Err(Status::internal("gateway down")),
            _ => Ok(None),
        }
    }

    /// Stand-in for the Sagittarius gateway's `FileService`.
    struct MockFileService;

    #[tonic::async_trait]
    impl FileService for MockFileService {
        async fn get_file_upload_url(
            &self,
            request: Request<GetFileUploadUrlRequest>,
        ) -> Result<Response<GetFileUploadUrlResponse>, Status> {
            assert_eq!(
                request.metadata().get("authentication").unwrap(),
                BACKEND_TOKEN
            );
            let request = request.into_inner();
            match request.file_name.as_str() {
                "reject.txt" => Ok(Response::new(GetFileUploadUrlResponse {
                    error: service_error_with_code("quota exceeded", "storage_name_taken"),
                    ..Default::default()
                })),
                "boom.txt" => Err(Status::internal("gateway down")),
                _ => {
                    assert_eq!(request.content_type, "text/plain");
                    assert_eq!(request.expires_at, Some(1_900_000_000_000));
                    assert_eq!(request.project_id, 7);
                    assert_eq!(request.execution_identifier, "exec-1");
                    assert_eq!(request.folder_path, "/exports");
                    assert_eq!(request.on_conflict, file_conflict::Strategy::Replace as i32);
                    Ok(Response::new(GetFileUploadUrlResponse {
                        id: 42,
                        url: "https://storage.example/upload/signed".into(),
                        url_expires_at: 1_800_000_000_000,
                        error: None,
                    }))
                }
            }
        }

        async fn get_file_download_url(
            &self,
            request: Request<GetFileDownloadUrlRequest>,
        ) -> Result<Response<GetFileDownloadUrlResponse>, Status> {
            assert_eq!(
                request.metadata().get("authentication").unwrap(),
                BACKEND_TOKEN
            );
            let request = request.into_inner();
            match request.id {
                404 => Ok(Response::new(GetFileDownloadUrlResponse {
                    error: service_error_with_code("file not found", "storage_object_not_found"),
                    ..Default::default()
                })),
                500 => Err(Status::internal("gateway down")),
                204 => Ok(Response::new(GetFileDownloadUrlResponse {
                    url: "https://storage.example/download/signed".into(),
                    url_expires_at: 1_800_000_000_000,
                    file: None,
                    error: None,
                })),
                id => {
                    assert_eq!(request.project_id, 7);
                    assert_eq!(request.execution_identifier, "exec-1");
                    Ok(Response::new(GetFileDownloadUrlResponse {
                        url: "https://storage.example/download/signed".into(),
                        url_expires_at: 1_800_000_000_000,
                        file: Some(FileMetadata {
                            id,
                            file_name: "a.bin".into(),
                            content_type: "application/octet-stream".into(),
                            byte_size: 12,
                            checksum: "deadbeef".into(),
                            expires_at: None,
                            path: "/a.bin".into(),
                        }),
                        error: None,
                    }))
                }
            }
        }

        async fn stat(
            &self,
            request: Request<gateway::FileStatRequest>,
        ) -> Result<Response<gateway::FileStatResponse>, Status> {
            assert_backend_token(&request);
            let request = request.into_inner();
            assert_eq!(request.project_id, 7);
            assert_eq!(request.execution_identifier, "exec-1");
            use gateway::file_stat_request::Target;
            let (id, path) = match request.target.unwrap() {
                Target::FileId(id) => (id, format!("/by-id/{id}")),
                Target::Path(path) => (1, path),
            };
            let error = special(&path)?;
            let entry = match path.as_str() {
                "/missing" => None,
                "/folder" => Some(gateway::file_stat_response::Entry::Folder(folder_metadata(
                    &path,
                ))),
                _ => Some(gateway::file_stat_response::Entry::File(file_metadata(
                    id, &path,
                ))),
            };
            Ok(Response::new(gateway::FileStatResponse { entry, error }))
        }

        async fn list_folder(
            &self,
            request: Request<gateway::FolderListRequest>,
        ) -> Result<Response<gateway::FolderListResponse>, Status> {
            assert_backend_token(&request);
            let request = request.into_inner();
            let error = special(&request.path)?;
            if error.is_some() {
                return Ok(Response::new(gateway::FolderListResponse {
                    listing: None,
                    error,
                }));
            }
            assert_eq!(request.project_id, 7);
            assert!(request.recursive);
            assert_eq!(request.pattern, "*.txt");
            assert_eq!(request.limit, 50);
            assert_eq!(request.cursor.as_deref(), Some("c1"));
            // "/empty" simulates a gateway that omits the listing.
            let listing = (request.path != "/empty").then(|| FolderListing {
                files: vec![file_metadata(1, "/docs/a.txt")],
                folders: vec![folder_metadata("/docs/sub")],
                next_cursor: Some("c2".into()),
            });
            Ok(Response::new(gateway::FolderListResponse {
                listing,
                error: None,
            }))
        }

        async fn create_folder(
            &self,
            request: Request<gateway::FolderCreateRequest>,
        ) -> Result<Response<gateway::FolderCreateResponse>, Status> {
            assert_backend_token(&request);
            let request = request.into_inner();
            let error = special(&request.path)?;
            Ok(Response::new(gateway::FolderCreateResponse {
                folder: error.is_none().then(|| folder_metadata(&request.path)),
                error,
            }))
        }

        async fn move_file(
            &self,
            request: Request<gateway::FileMoveRequest>,
        ) -> Result<Response<gateway::FileMoveResponse>, Status> {
            assert_backend_token(&request);
            let request = request.into_inner();
            use gateway::file_move_request::Source;
            let (id, source) = match request.source.unwrap() {
                Source::FileId(id) => (id, format!("/by-id/{id}")),
                Source::Path(path) => (1, path),
            };
            let error = special(&source)?;
            if error.is_none() {
                assert_eq!(request.destination_path, "/archive/");
                assert_eq!(request.on_conflict, file_conflict::Strategy::Rename as i32);
            }
            Ok(Response::new(gateway::FileMoveResponse {
                file: error
                    .is_none()
                    .then(|| file_metadata(id, "/archive/moved.txt")),
                error,
            }))
        }

        async fn delete_file(
            &self,
            request: Request<gateway::FileDeleteRequest>,
        ) -> Result<Response<gateway::FileDeleteResponse>, Status> {
            assert_backend_token(&request);
            let request = request.into_inner();
            use gateway::file_delete_request::Target;
            let (id, path) = match request.target.unwrap() {
                Target::FileId(id) => (id, format!("/by-id/{id}")),
                Target::Path(path) => (1, path),
            };
            let error = special(&path)?;
            Ok(Response::new(gateway::FileDeleteResponse {
                file: error.is_none().then(|| file_metadata(id, &path)),
                error,
            }))
        }

        async fn move_folder(
            &self,
            request: Request<gateway::FolderMoveRequest>,
        ) -> Result<Response<gateway::FolderMoveResponse>, Status> {
            assert_backend_token(&request);
            let request = request.into_inner();
            let error = special(&request.path)?;
            if error.is_none() {
                assert_eq!(request.destination_path, "/archive/");
            }
            Ok(Response::new(gateway::FolderMoveResponse {
                folder: error.is_none().then(|| folder_metadata("/archive/docs")),
                error,
            }))
        }

        async fn delete_folder(
            &self,
            request: Request<gateway::FolderDeleteRequest>,
        ) -> Result<Response<gateway::FolderDeleteResponse>, Status> {
            assert_backend_token(&request);
            let request = request.into_inner();
            let error = special(&request.path)?;
            if error.is_none() {
                assert!(request.recursive);
            }
            Ok(Response::new(gateway::FolderDeleteResponse {
                deleted_files: 3,
                deleted_folders: 2,
                error,
            }))
        }
    }

    fn assert_backend_token<T>(request: &Request<T>) {
        assert_eq!(
            request.metadata().get("authentication").unwrap(),
            BACKEND_TOKEN
        );
    }

    #[derive(Serialize)]
    struct Claims {
        sub: String,
        exp: u64,
    }

    fn jwt(secret: &str, sub: &str) -> String {
        encode(
            &Header::new(Algorithm::HS256),
            &Claims {
                sub: sub.into(),
                exp: 4_102_444_800,
            },
            &EncodingKey::from_secret(secret.as_bytes()),
        )
        .unwrap()
    }

    fn callers() -> ServiceConfiguration {
        let path =
            std::env::temp_dir().join(format!("aquila-file-test-{}.json", uuid::Uuid::new_v4()));
        std::fs::write(
            &path,
            r#"{"actions":[{"token":"action-secret","identifier":"my-action"}],
                "runtimes":[{"token":"runtime-fixture","identifier":"taurus"},
                            {"token":"other-fixture","identifier":"draco-rest"}]}"#,
        )
        .unwrap();
        let config = ServiceConfiguration::from_path(&path).unwrap();
        let _ = std::fs::remove_file(path);
        config
    }

    struct Harness {
        client: ActionFileServiceClient<Channel>,
        token: String,
    }

    async fn harness(with_backend: bool) -> Harness {
        // Sagittarius gRPC mock.
        let grpc = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let grpc_addr = grpc.local_addr().unwrap();
        tokio::spawn(async move {
            Server::builder()
                .add_service(FileServiceServer::new(MockFileService))
                .serve_with_incoming(TcpListenerStream::new(grpc))
                .await
                .unwrap();
        });
        let channel = Channel::from_shared(format!("http://{grpc_addr}"))
            .unwrap()
            .connect_lazy();

        let files = with_backend.then(|| {
            SagittariusFileServiceClient::new(channel, BACKEND_TOKEN.into(), Duration::from_secs(5))
        });

        // Aquila's ActionFileService under test.
        let aquila = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let aquila_addr = aquila.local_addr().unwrap();
        let service = AquilaActionFileService::new(callers(), files);
        tokio::spawn(async move {
            Server::builder()
                .add_service(ActionFileServiceServer::new(service))
                .serve_with_incoming(TcpListenerStream::new(aquila))
                .await
                .unwrap();
        });
        let client = ActionFileServiceClient::connect(format!("http://{aquila_addr}"))
            .await
            .unwrap();

        Harness {
            client,
            token: jwt("action-secret", "my-action"),
        }
    }

    fn with_token<T>(token: Option<&str>, message: T) -> Request<T> {
        let mut request = Request::new(message);
        if let Some(token) = token {
            request
                .metadata_mut()
                .insert("authorization", token.parse().unwrap());
        }
        request
    }

    fn upload_request(token: Option<&str>, file_name: &str) -> Request<FileUploadUrlRequest> {
        with_token(
            token,
            FileUploadUrlRequest {
                file_name: file_name.into(),
                content_type: "text/plain".into(),
                expires_at: Some(1_900_000_000_000),
                project_id: 7,
                execution_identifier: "exec-1".into(),
                folder_path: "/exports".into(),
                on_conflict: file_conflict::Strategy::Replace as i32,
            },
        )
    }

    fn download_request(token: Option<&str>, id: i64) -> Request<FileDownloadUrlRequest> {
        with_token(
            token,
            FileDownloadUrlRequest {
                id,
                project_id: 7,
                execution_identifier: "exec-1".into(),
            },
        )
    }

    fn upload_error(response: FileUploadUrlResponse) -> SharedError {
        match response.data {
            Some(file_upload_url_response::Data::Failure(error)) => error,
            other => panic!("expected failure, got {other:?}"),
        }
    }

    fn download_error(response: FileDownloadUrlResponse) -> SharedError {
        match response.data {
            Some(file_download_url_response::Data::Failure(error)) => error,
            other => panic!("expected failure, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn request_upload_returns_the_signed_url() {
        let mut h = harness(true).await;
        let response = h
            .client
            .request_upload(upload_request(Some(&h.token), "a.txt"))
            .await
            .unwrap()
            .into_inner();

        let Some(file_upload_url_response::Data::Upload(upload)) = response.data else {
            panic!("expected upload url, got {response:?}");
        };
        assert_eq!(upload.id, 42);
        assert_eq!(upload.url, "https://storage.example/upload/signed");
        assert_eq!(upload.url_expires_at, 1_800_000_000_000);
    }

    #[tokio::test]
    async fn request_download_returns_the_signed_url_and_metadata() {
        let mut h = harness(true).await;
        let response = h
            .client
            .request_download(download_request(Some(&h.token), 42))
            .await
            .unwrap()
            .into_inner();

        let Some(file_download_url_response::Data::Download(download)) = response.data else {
            panic!("expected download url, got {response:?}");
        };
        assert_eq!(download.url, "https://storage.example/download/signed");
        assert_eq!(download.url_expires_at, 1_800_000_000_000);
        let file = download.file.unwrap();
        assert_eq!(file.id, 42);
        assert_eq!(file.file_name, "a.bin");
    }

    #[tokio::test]
    async fn gateway_errors_are_mapped_to_failure() {
        let mut h = harness(true).await;

        let rejected = upload_error(
            h.client
                .request_upload(upload_request(Some(&h.token), "reject.txt"))
                .await
                .unwrap()
                .into_inner(),
        );
        assert_eq!(rejected.code, CODE_REJECTED);
        assert_eq!(rejected.category, "storage_name_taken");
        assert_eq!(rejected.message, "quota exceeded");

        let unreachable = upload_error(
            h.client
                .request_upload(upload_request(Some(&h.token), "boom.txt"))
                .await
                .unwrap()
                .into_inner(),
        );
        assert_eq!(unreachable.code, CODE_UPSTREAM);
        assert_eq!(unreachable.category, "Upstream");

        let missing = download_error(
            h.client
                .request_download(download_request(Some(&h.token), 404))
                .await
                .unwrap()
                .into_inner(),
        );
        assert_eq!(missing.code, CODE_REJECTED);
        assert_eq!(missing.category, "storage_object_not_found");
        assert_eq!(missing.message, "file not found");

        let unreachable = download_error(
            h.client
                .request_download(download_request(Some(&h.token), 500))
                .await
                .unwrap()
                .into_inner(),
        );
        assert_eq!(unreachable.code, CODE_UPSTREAM);
        assert_eq!(unreachable.category, "Upstream");

        let without_metadata = download_error(
            h.client
                .request_download(download_request(Some(&h.token), 204))
                .await
                .unwrap()
                .into_inner(),
        );
        assert_eq!(without_metadata.code, CODE_UPSTREAM);
        assert_eq!(
            without_metadata.message,
            "Sagittarius returned no file metadata"
        );
    }

    #[tokio::test]
    async fn invalid_arguments_are_rejected_before_reaching_the_gateway() {
        let mut h = harness(true).await;

        for (file_name, content_type, project_id) in [
            ("", "text/plain", 7),
            ("a.txt", "", 7),
            ("a.txt", "text/plain", 0),
        ] {
            let error = upload_error(
                h.client
                    .request_upload(with_token(
                        Some(&h.token),
                        FileUploadUrlRequest {
                            file_name: file_name.into(),
                            content_type: content_type.into(),
                            expires_at: None,
                            project_id,
                            execution_identifier: String::new(),
                            folder_path: String::new(),
                            on_conflict: 0,
                        },
                    ))
                    .await
                    .unwrap()
                    .into_inner(),
            );
            assert_eq!(error.code, CODE_INVALID_ARGUMENT);
        }

        for (id, project_id) in [(0, 7), (42, 0)] {
            let error = download_error(
                h.client
                    .request_download(with_token(
                        Some(&h.token),
                        FileDownloadUrlRequest {
                            id,
                            project_id,
                            execution_identifier: String::new(),
                        },
                    ))
                    .await
                    .unwrap()
                    .into_inner(),
            );
            assert_eq!(error.code, CODE_INVALID_ARGUMENT);
        }
    }

    #[tokio::test]
    async fn file_service_accepts_taurus_and_rejects_other_runtimes_and_forged_subjects() {
        let mut h = harness(true).await;
        let runtime = jwt("runtime-fixture", "taurus");
        let uploaded = h
            .client
            .request_upload(upload_request(Some(&runtime), "a.txt"))
            .await
            .unwrap()
            .into_inner();
        assert!(matches!(
            uploaded.data,
            Some(file_upload_url_response::Data::Upload(_))
        ));
        for token in [
            jwt("other-fixture", "draco-rest"),
            jwt("other-fixture", "taurus"),
            jwt("runtime-fixture", "my-action"),
            jwt("action-secret", "taurus"),
        ] {
            let error = h
                .client
                .request_download(download_request(Some(&token), 42))
                .await
                .unwrap_err();
            assert_eq!(error.code(), tonic::Code::Unauthenticated);
        }
    }

    #[tokio::test]
    async fn calls_without_a_valid_caller_jwt_are_unauthenticated() {
        let mut h = harness(true).await;

        let missing = h
            .client
            .request_upload(upload_request(None, "a.txt"))
            .await
            .unwrap_err();
        assert_eq!(missing.code(), tonic::Code::Unauthenticated);

        let wrong = h
            .client
            .request_upload(upload_request(
                Some(&jwt("other-secret", "my-action")),
                "a.txt",
            ))
            .await
            .unwrap_err();
        assert_eq!(wrong.code(), tonic::Code::Unauthenticated);

        let missing = h
            .client
            .request_download(download_request(None, 42))
            .await
            .unwrap_err();
        assert_eq!(missing.code(), tonic::Code::Unauthenticated);

        let wrong = h
            .client
            .request_download(download_request(Some("not-a-jwt"), 42))
            .await
            .unwrap_err();
        assert_eq!(wrong.code(), tonic::Code::Unauthenticated);
    }

    #[tokio::test]
    async fn static_mode_reports_file_storage_unavailable() {
        let mut h = harness(false).await;

        let upload = upload_error(
            h.client
                .request_upload(upload_request(Some(&h.token), "a.txt"))
                .await
                .unwrap()
                .into_inner(),
        );
        assert_eq!(upload.code, CODE_UNAVAILABLE);

        let download = download_error(
            h.client
                .request_download(download_request(Some(&h.token), 42))
                .await
                .unwrap()
                .into_inner(),
        );
        assert_eq!(download.code, CODE_UNAVAILABLE);
        assert_eq!(
            download.message,
            "file storage requires a Sagittarius connection"
        );
    }

    // ---- file tree RPCs ----------------------------------------------------

    /// Which behaviour of the mock gateway (or of validation) a request hits.
    #[derive(Clone, Copy)]
    enum Case {
        Ok,
        Invalid,
        Reject,
        Boom,
    }

    impl Case {
        /// Path understood by the mock gateway.
        fn path(self, ok: &str) -> String {
            match self {
                Case::Reject => REJECT.into(),
                Case::Boom => BOOM.into(),
                _ => ok.into(),
            }
        }

        /// Project id: invalid for [`Case::Invalid`].
        fn project(self) -> i64 {
            match self {
                Case::Invalid => 0,
                _ => 7,
            }
        }
    }

    fn stat_request(token: Option<&str>, case: Case) -> Request<FileStatRequest> {
        with_token(
            token,
            FileStatRequest {
                project_id: case.project(),
                execution_identifier: "exec-1".into(),
                target: Some(file_stat_request::Target::Path(case.path("/docs/a.txt"))),
            },
        )
    }

    fn list_request(token: Option<&str>, case: Case) -> Request<FolderListRequest> {
        with_token(
            token,
            FolderListRequest {
                project_id: 7,
                execution_identifier: "exec-1".into(),
                path: case.path("/docs"),
                recursive: true,
                pattern: "*.txt".into(),
                limit: if matches!(case, Case::Invalid) {
                    1001
                } else {
                    50
                },
                cursor: Some("c1".into()),
            },
        )
    }

    fn create_folder_request(token: Option<&str>, case: Case) -> Request<FolderCreateRequest> {
        with_token(
            token,
            FolderCreateRequest {
                project_id: case.project(),
                execution_identifier: "exec-1".into(),
                path: case.path("/docs/new"),
            },
        )
    }

    fn move_file_request(token: Option<&str>, case: Case) -> Request<FileMoveRequest> {
        with_token(
            token,
            FileMoveRequest {
                project_id: case.project(),
                execution_identifier: "exec-1".into(),
                source: Some(file_move_request::Source::Path(case.path("/docs/a.txt"))),
                destination_path: "/archive/".into(),
                on_conflict: file_conflict::Strategy::Rename as i32,
            },
        )
    }

    fn delete_file_request(token: Option<&str>, case: Case) -> Request<FileDeleteRequest> {
        with_token(
            token,
            FileDeleteRequest {
                project_id: case.project(),
                execution_identifier: "exec-1".into(),
                target: Some(file_delete_request::Target::Path(case.path("/docs/a.txt"))),
            },
        )
    }

    fn move_folder_request(token: Option<&str>, case: Case) -> Request<FolderMoveRequest> {
        with_token(
            token,
            FolderMoveRequest {
                project_id: case.project(),
                execution_identifier: "exec-1".into(),
                path: case.path("/docs"),
                destination_path: "/archive/".into(),
            },
        )
    }

    fn delete_folder_request(token: Option<&str>, case: Case) -> Request<FolderDeleteRequest> {
        with_token(
            token,
            FolderDeleteRequest {
                project_id: case.project(),
                execution_identifier: "exec-1".into(),
                path: case.path("/docs"),
                recursive: true,
            },
        )
    }

    /// Test-only access to the failure inside a response.
    trait Failed {
        fn failed(self) -> Option<SharedError>;
    }

    macro_rules! failed {
        ($($response:ty => $module:ident),* $(,)?) => {$(
            impl Failed for $response {
                fn failed(self) -> Option<SharedError> {
                    match self.data {
                        Some($module::Data::Failure(error)) => Some(error),
                        _ => None,
                    }
                }
            }
        )*};
    }

    failed!(
        FileStatResponse => file_stat_response,
        FolderListResponse => folder_list_response,
        FolderCreateResponse => folder_create_response,
        FileMoveResponse => file_move_response,
        FileDeleteResponse => file_delete_response,
        FolderMoveResponse => folder_move_response,
        FolderDeleteResponse => folder_delete_response,
    );

    /// Success path of one RPC, with a body written per RPC.
    macro_rules! success_test {
        ($name:ident, $method:ident, $request:ident, |$response:ident| $check:block) => {
            #[tokio::test]
            async fn $name() {
                let mut h = harness(true).await;
                let $response = h
                    .client
                    .$method($request(Some(&h.token), Case::Ok))
                    .await
                    .unwrap()
                    .into_inner();
                $check
            }
        };
    }

    /// The failure paths every file tree RPC shares.
    macro_rules! failure_tests {
        ($module:ident, $method:ident, $request:ident) => {
            mod $module {
                use super::*;

                #[tokio::test]
                async fn sagittarius_rejection_maps_to_aq_file_0003() {
                    let mut h = harness(true).await;
                    let error = h
                        .client
                        .$method($request(Some(&h.token), Case::Reject))
                        .await
                        .unwrap()
                        .into_inner()
                        .failed()
                        .unwrap();
                    assert_eq!(error.code, CODE_REJECTED);
                    assert_eq!(error.category, "storage_name_taken");
                    assert_eq!(error.message, "name already taken");
                }

                #[tokio::test]
                async fn transport_error_maps_to_aq_file_0004() {
                    let mut h = harness(true).await;
                    let error = h
                        .client
                        .$method($request(Some(&h.token), Case::Boom))
                        .await
                        .unwrap()
                        .into_inner()
                        .failed()
                        .unwrap();
                    assert_eq!(error.code, CODE_UPSTREAM);
                    assert_eq!(error.category, "Upstream");
                }

                #[tokio::test]
                async fn invalid_arguments_are_rejected_locally() {
                    let mut h = harness(true).await;
                    let error = h
                        .client
                        .$method($request(Some(&h.token), Case::Invalid))
                        .await
                        .unwrap()
                        .into_inner()
                        .failed()
                        .unwrap();
                    assert_eq!(error.code, CODE_INVALID_ARGUMENT);
                }

                #[tokio::test]
                async fn unauthenticated_calls_are_refused() {
                    let mut h = harness(true).await;
                    let status = h
                        .client
                        .$method($request(None, Case::Ok))
                        .await
                        .unwrap_err();
                    assert_eq!(status.code(), tonic::Code::Unauthenticated);
                    let status = h
                        .client
                        .$method($request(Some("not-a-jwt"), Case::Ok))
                        .await
                        .unwrap_err();
                    assert_eq!(status.code(), tonic::Code::Unauthenticated);
                }

                #[tokio::test]
                async fn static_mode_reports_unavailable() {
                    let mut h = harness(false).await;
                    let error = h
                        .client
                        .$method($request(Some(&h.token), Case::Ok))
                        .await
                        .unwrap()
                        .into_inner()
                        .failed()
                        .unwrap();
                    assert_eq!(error.code, CODE_UNAVAILABLE);
                }
            }
        };
    }

    failure_tests!(stat, stat, stat_request);
    failure_tests!(list_folder, list_folder, list_request);
    failure_tests!(create_folder, create_folder, create_folder_request);
    failure_tests!(move_file, move_file, move_file_request);
    failure_tests!(delete_file, delete_file, delete_file_request);
    failure_tests!(move_folder, move_folder, move_folder_request);
    failure_tests!(delete_folder, delete_folder, delete_folder_request);

    success_test!(stat_returns_a_file, stat, stat_request, |response| {
        let Some(file_stat_response::Data::Stat(stat)) = response.data else {
            panic!("expected stat, got {response:?}");
        };
        let Some(file_stat::Entry::File(file)) = stat.entry else {
            panic!("expected a file, got {stat:?}");
        };
        assert_eq!(file.path, "/docs/a.txt");
    });

    #[tokio::test]
    async fn stat_returns_a_folder_by_path_and_a_file_by_id() {
        let mut h = harness(true).await;
        let folder = h
            .client
            .stat(with_token(
                Some(&h.token),
                FileStatRequest {
                    project_id: 7,
                    execution_identifier: "exec-1".into(),
                    target: Some(file_stat_request::Target::Path("/folder".into())),
                },
            ))
            .await
            .unwrap()
            .into_inner();
        let Some(file_stat_response::Data::Stat(FileStat {
            entry: Some(file_stat::Entry::Folder(folder)),
        })) = folder.data
        else {
            panic!("expected a folder");
        };
        assert_eq!(folder.path, "/folder");

        let file = h
            .client
            .stat(with_token(
                Some(&h.token),
                FileStatRequest {
                    project_id: 7,
                    execution_identifier: "exec-1".into(),
                    target: Some(file_stat_request::Target::FileId(5)),
                },
            ))
            .await
            .unwrap()
            .into_inner();
        let Some(file_stat_response::Data::Stat(FileStat {
            entry: Some(file_stat::Entry::File(file)),
        })) = file.data
        else {
            panic!("expected a file");
        };
        assert_eq!(file.id, 5);
    }

    #[tokio::test]
    async fn stat_of_a_missing_entry_is_not_an_error() {
        let mut h = harness(true).await;
        let response = h
            .client
            .stat(with_token(
                Some(&h.token),
                FileStatRequest {
                    project_id: 7,
                    execution_identifier: "exec-1".into(),
                    target: Some(file_stat_request::Target::Path("/missing".into())),
                },
            ))
            .await
            .unwrap()
            .into_inner();
        let Some(file_stat_response::Data::Stat(stat)) = response.data else {
            panic!("expected stat, got {response:?}");
        };
        assert_eq!(stat.entry, None);
    }

    success_test!(
        list_folder_returns_the_listing,
        list_folder,
        list_request,
        |response| {
            let Some(folder_list_response::Data::Listing(listing)) = response.data else {
                panic!("expected listing, got {response:?}");
            };
            assert_eq!(listing.files.len(), 1);
            assert_eq!(listing.folders[0].path, "/docs/sub");
            assert_eq!(listing.next_cursor.as_deref(), Some("c2"));
        }
    );

    #[tokio::test]
    async fn list_folder_without_listing_is_an_upstream_failure() {
        let mut h = harness(true).await;
        let mut request = list_request(Some(&h.token), Case::Ok);
        request.get_mut().path = "/empty".into();
        let error = h
            .client
            .list_folder(request)
            .await
            .unwrap()
            .into_inner()
            .failed()
            .unwrap();
        assert_eq!(error.code, CODE_UPSTREAM);
        assert_eq!(error.message, "Sagittarius returned no folder listing");
    }

    #[test]
    fn list_limit_and_root_path_are_validated() {
        let request = |path: &str, limit| FolderListRequest {
            project_id: 7,
            path: path.into(),
            limit,
            ..Default::default()
        };
        for (path, limit) in [("", 0), ("/", 1000), ("/docs", 100)] {
            assert!(validate_list(&request(path, limit)).is_ok());
        }
        for limit in [-1, 1001] {
            assert!(validate_list(&request("/", limit)).is_err());
        }
    }

    success_test!(
        create_folder_returns_the_folder,
        create_folder,
        create_folder_request,
        |response| {
            let Some(folder_create_response::Data::Folder(folder)) = response.data else {
                panic!("expected folder, got {response:?}");
            };
            assert_eq!(folder.path, "/docs/new");
        }
    );

    success_test!(
        move_file_returns_the_file,
        move_file,
        move_file_request,
        |response| {
            let Some(file_move_response::Data::File(file)) = response.data else {
                panic!("expected file, got {response:?}");
            };
            assert_eq!(file.path, "/archive/moved.txt");
        }
    );

    success_test!(
        delete_file_returns_the_deleted_file,
        delete_file,
        delete_file_request,
        |response| {
            let Some(file_delete_response::Data::File(file)) = response.data else {
                panic!("expected file, got {response:?}");
            };
            assert_eq!(file.path, "/docs/a.txt");
        }
    );

    success_test!(
        move_folder_returns_the_folder,
        move_folder,
        move_folder_request,
        |response| {
            let Some(folder_move_response::Data::Folder(folder)) = response.data else {
                panic!("expected folder, got {response:?}");
            };
            assert_eq!(folder.path, "/archive/docs");
        }
    );

    success_test!(
        delete_folder_returns_the_counts,
        delete_folder,
        delete_folder_request,
        |response| {
            let Some(folder_delete_response::Data::Result(result)) = response.data else {
                panic!("expected result, got {response:?}");
            };
            assert_eq!(result.deleted_files, 3);
            assert_eq!(result.deleted_folders, 2);
        }
    );

    #[tokio::test]
    async fn targets_are_validated_locally() {
        let mut h = harness(true).await;

        // Unset oneof, non-positive file id, empty path.
        for target in [
            None,
            Some(file_stat_request::Target::FileId(0)),
            Some(file_stat_request::Target::Path("  ".into())),
        ] {
            let mut request = stat_request(Some(&h.token), Case::Ok);
            request.get_mut().target = target;
            let error = h.client.stat(request).await.unwrap().into_inner().failed();
            assert_eq!(error.unwrap().code, CODE_INVALID_ARGUMENT);
        }

        for source in [None, Some(file_move_request::Source::FileId(-1))] {
            let mut request = move_file_request(Some(&h.token), Case::Ok);
            request.get_mut().source = source;
            let error = h
                .client
                .move_file(request)
                .await
                .unwrap()
                .into_inner()
                .failed();
            assert_eq!(error.unwrap().code, CODE_INVALID_ARGUMENT);
        }
        let mut request = move_file_request(Some(&h.token), Case::Ok);
        request.get_mut().destination_path = String::new();
        let error = h
            .client
            .move_file(request)
            .await
            .unwrap()
            .into_inner()
            .failed();
        assert_eq!(error.unwrap().code, CODE_INVALID_ARGUMENT);

        for target in [None, Some(file_delete_request::Target::FileId(0))] {
            let mut request = delete_file_request(Some(&h.token), Case::Ok);
            request.get_mut().target = target;
            let error = h
                .client
                .delete_file(request)
                .await
                .unwrap()
                .into_inner()
                .failed();
            assert_eq!(error.unwrap().code, CODE_INVALID_ARGUMENT);
        }

        let mut request = create_folder_request(Some(&h.token), Case::Ok);
        request.get_mut().path = String::new();
        let error = h
            .client
            .create_folder(request)
            .await
            .unwrap()
            .into_inner()
            .failed();
        assert_eq!(error.unwrap().code, CODE_INVALID_ARGUMENT);

        let mut request = move_folder_request(Some(&h.token), Case::Ok);
        request.get_mut().destination_path = String::new();
        let error = h
            .client
            .move_folder(request)
            .await
            .unwrap()
            .into_inner()
            .failed();
        assert_eq!(error.unwrap().code, CODE_INVALID_ARGUMENT);

        let mut request = delete_folder_request(Some(&h.token), Case::Ok);
        request.get_mut().path = String::new();
        let error = h
            .client
            .delete_folder(request)
            .await
            .unwrap()
            .into_inner()
            .failed();
        assert_eq!(error.unwrap().code, CODE_INVALID_ARGUMENT);
    }

    #[test]
    fn a_rejection_without_a_code_uses_the_rejected_category() {
        let error = rejected(ServiceError {
            message: "nope".into(),
            details: vec![],
            code: String::new(),
        });
        assert_eq!(error.code, CODE_REJECTED);
        assert_eq!(error.category, "Rejected");
        assert_eq!(error.message, "nope");
    }
}
