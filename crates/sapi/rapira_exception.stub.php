<?php

/** @generate-class-entries */

namespace Rapira\Exception {
    /** Marker for everything Rapira throws, errors included. A supervisor's catch. */
    interface RapiraThrowable extends \Throwable
    {
    }

    /**
     * No more units for this app instance: finish the units in flight and leave the worker loop.
     * The next app instance in the same worker gets the units that wait. Thrown again by every later call.
     */
    class ClosedException extends \RuntimeException implements RapiraThrowable
    {
    }

    /** The wait elapsed. Never means the source is closed. */
    class TimeoutException extends \RuntimeException implements RapiraThrowable
    {
    }

    /** The host had already closed the unit: deadline, drain, gone client, lost lease. */
    class WorkDiscardedException extends \RuntimeException implements RapiraThrowable
    {
    }

    /** get_dispatcher() outside dispatcher mode. */
    class NoDispatcherError extends \Error implements RapiraThrowable
    {
    }

    /** handle_request() outside worker mode. */
    class NotInWorkerModeError extends \Error implements RapiraThrowable
    {
    }

    /** The unit was already finalized by this worker. */
    class AlreadyFinalizedError extends \Error implements RapiraThrowable
    {
    }

    /** A client plugin's get_client() was called while the host does not run that plugin. */
    class NoClientError extends \Error implements RapiraThrowable
    {
    }
}
