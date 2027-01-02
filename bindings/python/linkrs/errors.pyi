from typing import Any, Optional, Type

LINKRS_OK: int
LINKRS_ERROR: int
LINKRS_INTERNAL: int
LINKRS_PERM: int
LINKRS_ABORT: int
LINKRS_BUSY: int
LINKRS_LOCKED: int
LINKRS_NOMEM: int
LINKRS_READONLY: int
LINKRS_INTERRUPT: int
LINKRS_IOERR: int
LINKRS_CORRUPT: int
LINKRS_NOTFOUND: int
LINKRS_FULL: int
LINKRS_CANTOPEN: int
LINKRS_PROTOCOL: int
LINKRS_SCHEMA: int
LINKRS_TOOBIG: int
LINKRS_CONSTRAINT: int
LINKRS_MISMATCH: int
LINKRS_MISUSE: int
LINKRS_RANGE: int
LINKRS_NOT_IMPLEMENTED: int

EXTENDED_NONE: int

class LinkrsError(Exception):
    code: int
    extended: int
    offset: Optional[int]
    def __init__(
        self,
        message: str = ...,
        code: int = ...,
        extended: int = ...,
        offset: Optional[int] = ...,
    ) -> None: ...

class BusyError(LinkrsError): ...
class ReadonlyError(LinkrsError): ...
class NotFoundError(LinkrsError): ...
class SchemaError(LinkrsError): ...
class ConstraintError(LinkrsError): ...
class TypeMismatchError(LinkrsError): ...
class MisuseError(LinkrsError): ...

def raise_for_code(
    code: int,
    message: str,
    extended: int = ...,
    offset: Optional[int] = ...,
) -> None: ...
